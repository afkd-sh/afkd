//! The proto 2 plugin manifest fixtures the plugin host's and the daemon's tests share: the
//! format and its rules are [`afkd_lang::manifest`]'s, and these tests read realistic manifests
//! through it.

/// A realistic provider: two handle types, one with its fields inline and one with
/// `[[handle.field]]` tables; a claiming main trigger with typed settings of every shape
/// (a wide-glyph default among them) and slots either side of the run, each passed a
/// `Card`; a second claiming trigger passed a `Pull_Request`; a worker with reply fields;
/// an action taking a `Card` first, then positional and named-only params; and a
/// withable taking a `Card`.
const KANBAN: &str = r#"
[[handle]]
name = "Card"
field = [ { name = "title", type = "str" }, { name = "url", type = "str" } ]

[[handle]]
name = "Pull_Request"

  [[handle.field]]
  name = "number"
  type = "int"

[[kind]]
name = "card"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "board"
  type = "str"
  required = true

  [[kind.setting]]
  name = "discuss_with"
  type = "enum"
  values = ["Owner", "Anyone"]
  default = "Owner"

  [[kind.setting]]
  name = "min_age"
  type = "duration"
  jitter = true
  default = "90m"

  [[kind.setting]]
  name = "settle"
  type = "duration"
  default = "30s"

  [[kind.setting]]
  name = "review_list"
  type = "str"
  default = "Revue — 監視 ✓"

  [[kind.setting]]
  name = "labels"
  type = "list[enum]"
  values = ["Bug", "Chore"]
  default = ["Bug"]

  [[kind.setting]]
  name = "limits"
  type = "map[str, int]"
  default = { open = 3, "in review" = 1 }

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_claim"
  when = "pre"
  param = [ { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_done"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

  [[kind.slot]]
  name = "on_park"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

  [[kind.slot]]
  name = "on_fail"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

[[kind]]
name = "pr"
role = "trigger"
claims = true

  [[kind.setting]]
  name = "repo"
  type = "str"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "pr", type = "Pull_Request" } ]

  [[kind.slot]]
  name = "on_merged"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "pr", type = "Pull_Request" },
    { name = "outcome", type = "afkd.Outcome" },
  ]

[[kind]]
name = "fast"
role = "worker"

  [[kind.setting]]
  name = "tier"
  type = "enum"
  values = ["Small", "Large"]

  [[kind.reply]]
  name = "tokens"
  type = "int"

  [[kind.reply]]
  name = "labels"
  type = "list[str]"

[[action]]
name = "move_to"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "list"
  type = "str"
  required = true

  [[action.param]]
  name = "at"
  type = "enum"
  values = ["Top", "Bottom"]
  named_only = true
  default = "Top"

  [[action.param]]
  name = "note"
  type = "str"
  named_only = true

[[withable]]
name = "lock"

  [[withable.param]]
  name = "card"
  type = "Card"
  required = true

  [[withable.param]]
  name = "ttl"
  type = "duration"
  named_only = true
  default = "5m"
"#;

/// A realistic proto 2 provider manifest declaring `name`: [`KANBAN`]'s tables under
/// a provider header, shared by the tests of discovery, install and the v2 config load so
/// they all read the one plugin.
#[must_use]
pub fn kanban_fixture(name: &str) -> String {
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
         source = \"https://example.com/afkd-kanban\"\nexec = \"afkd-kanban\"\n{KANBAN}"
    )
}

/// A provider whose structs nest, for the tests of what crosses the wire: a `Message` that
/// holds its `Chat`, the message it replies to and its `owner`, an `Account` whose `token` is
/// secret; a handle `Update` holding a `Message`; the main kind `update`, passing its slots
/// that handle; and actions that take, return or make them.
#[cfg(test)]
pub(crate) const NESTED: &str = r#"
name = "@test/bot"
version = "0.1.0"
proto = 2
shape = "provider"
exec = "afkd-test-bot"

[[struct]]
name = "Message"
field = [
  { name = "text", type = "str?" },
  { name = "chat", type = "Chat" },
  { name = "reply_to_message", type = "Message?" },
  { name = "owner", type = "Account?" },
]

[[struct]]
name = "Chat"
field = [ { name = "id", type = "int" } ]

[[struct]]
name = "Account"
field = [ { name = "token", type = "str", secret = true } ]

[[struct]]
name = "Button"
field = [ { name = "text", type = "str" } ]

[[handle]]
name = "Update"
field = [ { name = "message", type = "Message" } ]

[[kind]]
name = "update"
role = "trigger"
main = true
claims = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "update", type = "Update" } ]

[[action]]
name = "echo"
returns = "Message"

  [[action.param]]
  name = "value"
  type = "Message"
  required = true

[[action]]
name = "keys"
returns = "list[list[Button]]"

  [[action.param]]
  name = "value"
  type = "list[list[Button]]"
  required = true

[[action]]
name = "make"
returns = "Update"

[[action]]
name = "makes"
returns = "list[Update]"
"#;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use std::sync::Arc;

    use afkd_lang::schema::{
        plugin_enum, CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType,
        SlotParam, SlotSig, StrRule, StructField, StructSchema, StructTable, Timing,
    };
    use afkd_lang::types::Type;
    use afkd_lang::{Entries, Float, Schema, Value, ValueType};

    use afkd_lang::manifest::{self, read, Manifest};
    use afkd_lang::{PluginSchema, PluginShape};

    use super::*;

    /// The header every fixture shares; `read` sees only the tables after it.
    const HEADER: &str = "name = \"@acme/kanban\"\nversion = \"0.1.0\"\nproto = 2\n\
                          shape = \"provider\"\nsource = \"https://example.com/afkd-kanban\"\n\
                          exec = \"afkd-kanban\"\n";

    fn kanban() -> Manifest {
        read(
            &kanban_fixture("@acme/kanban"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("the kanban manifest reads: {problem}"))
    }

    /// The problem `read` refuses `tables` with, under the provider header.
    fn problem(tables: &str) -> String {
        problem_as(tables, "@acme/kanban", PluginShape::Provider)
    }

    fn problem_as(tables: &str, install: &str, shape: PluginShape) -> String {
        match read(&format!("{HEADER}{tables}"), install, shape) {
            Ok(read) => panic!("{tables} was accepted: {:?}", read.schema),
            Err(problem) => problem,
        }
    }

    /// The signature of slot `key` on trigger kind `kind` that `tables`, under the provider
    /// header, read into.
    fn pre_slot(tables: &str, kind: &str, key: &str) -> SlotSig {
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("{tables} was refused: {problem}"));
        match read.schema.triggers[kind].settings.key(key).map(|k| &k.ty) {
            Some(ValueType::Slot(sig)) => sig.clone(),
            other => panic!("{key} on {kind} is no slot: {other:?}"),
        }
    }

    /// `[[kind]]` `name` of `role` holding `body`.
    fn kind(name: &str, role: &str, body: &str) -> String {
        format!("[[kind]]\nname = \"{name}\"\nrole = \"{role}\"\n{body}")
    }

    /// A `[[kind.setting]]` table of `name` with `rest`.
    fn setting(name: &str, rest: &str) -> String {
        format!("[[kind.setting]]\nname = \"{name}\"\n{rest}\n")
    }

    fn param(name: &str, rest: &str) -> String {
        format!("[[action.param]]\nname = \"{name}\"\n{rest}\n")
    }

    fn action(name: &str, params: &str) -> String {
        format!("[[action]]\nname = \"{name}\"\n{params}")
    }

    /// A `[[kind.slot]]` table `name`, run `when` (none when empty), passed `params`: each
    /// a `name: type` pair.
    fn slot(name: &str, when: &str, params: &[(&str, &str)]) -> String {
        let when = match when {
            "" => String::new(),
            when => format!("when = \"{when}\"\n"),
        };
        let params: Vec<String> = params
            .iter()
            .map(|(name, ty)| format!("{{ name = \"{name}\", type = \"{ty}\" }}"))
            .collect();
        format!(
            "[[kind.slot]]\nname = \"{name}\"\n{when}param = [ {} ]\n",
            params.join(", ")
        )
    }

    /// A trigger kind `name` that claims nothing, holding `body` and an `on_run` passed the
    /// run.
    fn trigger(name: &str, body: &str) -> String {
        kind(
            name,
            "trigger",
            &format!("{body}{}", slot("on_run", "", &[("run", "afkd.Run")])),
        )
    }

    /// A `[[handle]]` table `name` with the inline `fields`, each `name: type`.
    fn handle(name: &str, fields: &[(&str, &str)]) -> String {
        let fields: Vec<String> = fields
            .iter()
            .map(|(name, ty)| format!("{{ name = \"{name}\", type = \"{ty}\" }}"))
            .collect();
        format!(
            "[[handle]]\nname = \"{name}\"\nfield = [ {} ]\n",
            fields.join(", ")
        )
    }

    /// `@acme/kanban`'s handle type `name`.
    fn handle_type(name: &str) -> Type {
        Type::Handle {
            install: "@acme/kanban".into(),
            name: name.into(),
        }
    }

    fn param_schema(
        name: &str,
        ty: ValueType,
        named_only: bool,
        required: bool,
        default: Option<Value>,
    ) -> ParamSchema {
        ParamSchema {
            name: name.into(),
            ty: ParamType::Value(ty),
            named_only,
            required,
            default,
        }
    }

    /// `ty?`, as a manifest's type reads.
    fn optional(ty: ValueType) -> ValueType {
        let checked = Type::optional(ty.checked());
        ValueType::Optional(Box::new(ty), checked)
    }

    /// A required handle parameter `name` of `@acme/kanban`'s handle type `ty`.
    fn handle_param(name: &str, ty: &str) -> ParamSchema {
        ParamSchema {
            name: name.into(),
            ty: ParamType::Handle(handle_type(ty)),
            named_only: false,
            required: true,
            default: None,
        }
    }

    #[test]
    fn a_provider_manifest_reads_into_its_schema() {
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        // Each slot is passed what the manifest names: the run once there is one, the
        // kind's handle, and after the run the outcome.
        let passed = |item: &str, ty: &str, timing| {
            let mut params = Vec::new();
            if timing != Timing::PreRun {
                params.push(SlotParam::new("run", Type::Run));
            }
            params.push(SlotParam::new(item, handle_type(ty)));
            if timing == Timing::PostRun {
                params.push(SlotParam::new("outcome", Type::Outcome));
            }
            params
        };
        let hook = |timing| ValueType::Slot(SlotSig::new(timing, passed("card", "Card", timing)));
        let card = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", ValueType::string()).required(),
                Key::new("discuss_with", ValueType::words(&["Owner", "Anyone"]))
                    .default(Value::Str("Owner".into())),
                Key::new("min_age", ValueType::Duration)
                    .jitter()
                    .default(Value::Duration(90 * 60_000)),
                Key::new("settle", ValueType::Duration).default(Value::Duration(30_000)),
                Key::new("review_list", ValueType::string())
                    .default(Value::Str("Revue — 監視 ✓".into())),
                Key::new(
                    "labels",
                    ValueType::list(ValueType::words(&["Bug", "Chore"])),
                )
                .default(Value::List(vec![Value::Str("Bug".into())])),
                Key::new("limits", ValueType::Map(Box::new(int()), MapKeys::Any)).default(
                    Value::Map(Entries::from([
                        ("in review".into(), Value::Int(1)),
                        ("open".into(), Value::Int(3)),
                    ])),
                ),
                Key::new("on_claim", hook(Timing::PreRun)),
                Key::new("on_done", hook(Timing::PostRun)),
                Key::new("on_park", hook(Timing::PostRun)),
                Key::new("on_fail", hook(Timing::PostRun)),
            ]),
            on_run: passed("card", "Card", Timing::Run),
            claims: true,
            reply: BTreeMap::new(),
            slot_values: Vec::new(),
        };
        let pr = KindSchema {
            settings: Schema::new(vec![
                Key::new("repo", ValueType::string()).required(),
                Key::new(
                    "on_merged",
                    ValueType::Slot(SlotSig::new(
                        Timing::PostRun,
                        passed("pr", "Pull_Request", Timing::PostRun),
                    )),
                ),
            ]),
            on_run: passed("pr", "Pull_Request", Timing::Run),
            claims: true,
            reply: BTreeMap::new(),
            slot_values: Vec::new(),
        };
        let fast = KindSchema {
            settings: Schema::new(vec![Key::new(
                "tier",
                ValueType::words(&["Small", "Large"]),
            )]),
            on_run: Vec::new(),
            claims: false,
            reply: BTreeMap::from([
                ("labels".into(), ValueType::list(ValueType::string())),
                ("tokens".into(), int()),
            ]),
            slot_values: Vec::new(),
        };
        let expected = PluginSchema {
            main: Some("card".into()),
            triggers: BTreeMap::from([("card".into(), card), ("pr".into(), pr)]),
            workers: BTreeMap::from([("fast".into(), fast)]),
            config: None,
            actions: BTreeMap::from([(
                "move_to".into(),
                CallSchema {
                    params: vec![
                        handle_param("card", "Card"),
                        param_schema("list", ValueType::string(), false, true, None),
                        param_schema(
                            "at",
                            ValueType::words(&["Top", "Bottom"]),
                            true,
                            false,
                            Some(Value::Str("Top".into())),
                        ),
                        param_schema("note", ValueType::string(), true, false, None),
                    ],
                    returns: None,
                },
            )]),
            withables: BTreeMap::from([(
                "lock".into(),
                CallSchema {
                    params: vec![
                        handle_param("card", "Card"),
                        param_schema(
                            "ttl",
                            ValueType::Duration,
                            true,
                            false,
                            Some(Value::Duration(5 * 60_000)),
                        ),
                    ],
                    returns: None,
                },
            )]),
            handles: BTreeMap::from([
                (
                    "Card".into(),
                    HandleSchema {
                        fields: BTreeMap::from([
                            ("title".into(), ValueType::string()),
                            ("url".into(), ValueType::string()),
                        ]),
                    },
                ),
                (
                    "Pull_Request".into(),
                    HandleSchema {
                        fields: BTreeMap::from([("number".into(), int())]),
                    },
                ),
            ]),
            enums: BTreeMap::new(),
            structs: StructTable::new("@acme/kanban", []),
        };
        let read = kanban();
        assert_eq!(read.schema, expected);
        assert_eq!(
            read.listing,
            [
                "service kanban",
                "service kanban.pr",
                "agent kanban.fast",
                "action kanban.move_to",
                "withable kanban.lock",
            ]
        );

        // A main *worker* is listed as the bare leaf, as the main trigger is.
        let read = manifest::read(
            &format!("{HEADER}{}", kind("fast", "worker", "main = true\n")),
            "@local/kanban",
            PluginShape::Provider,
        )
        .expect("a main worker reads");
        assert_eq!(read.schema.main.as_deref(), Some("fast"));
        assert_eq!(read.listing, ["agent kanban"]);
    }

    /// A `[config]` is its plugin's own settings file's schema: a companion's, and a
    /// provider's — what each child afkd starts for one of its calls is sent (reference §13.9),
    /// read beside its kinds, actions and withables and listed as none of them. A duration
    /// default reads as its milliseconds. With no `[config]` there is no config schema.
    #[test]
    fn a_companion_or_provider_config_is_typed() {
        let companion = "[config]\n\
            [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
            [[config.setting]]\nname = \"token\"\ntype = \"str\"\nrequired = true\n\
            [[config.setting]]\nname = \"allow\"\ntype = \"list[str]\"\n\
            [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n\
            [[config.setting]]\nname = \"env\"\ntype = \"map[str, str]\"\n";
        let provider = "\n[config]\n\
            [[config.setting]]\nname = \"token\"\ntype = \"str\"\nrequired = true\n\
            [[config.setting]]\nname = \"boards\"\ntype = \"list[str]\"\n\
            [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n";
        for (text, install, shape, names, listing) in [
            (
                format!("{HEADER}{companion}"),
                "@examples/web_ui",
                PluginShape::Companion,
                &["port", "token", "allow", "refresh", "env"][..],
                Vec::new(),
            ),
            (
                format!("{}{provider}", kanban_fixture("@acme/kanban")),
                "@acme/kanban",
                PluginShape::Provider,
                &["token", "boards", "refresh"],
                kanban().listing,
            ),
        ] {
            let read = read(&text, install, shape).expect("a config reads");
            assert_eq!(read.listing, listing, "{install}: the config lists nothing");
            let config = read.schema.config.expect("the config schema");
            assert_eq!(config.names(), names, "{install}");
            assert!(config.key("token").is_some_and(|k| k.required), "{install}");
            assert_eq!(
                config.key("refresh").and_then(|k| k.default.clone()),
                Some(Value::Duration(30_000)),
                "{install}"
            );
        }
        let bare = read(HEADER, "@examples/web_ui", PluginShape::Companion).expect("reads");
        assert_eq!(bare.schema.config, None);
        assert_eq!(kanban().schema.config, None);
    }

    #[test]
    fn every_manifest_rule_names_its_cause() {
        // Every rule `read` holds a manifest to, one row per distinct refusal, each the one
        // sentence afkd prints; the `Ok` rows are what the same rules allow. Under the
        // provider header unless a row names another install or shape.
        use PluginShape::{Companion, ConfPack, Provider};
        let ok = Ok::<(), String>(());
        let no = |sentence: &str| Err::<(), String>(sentence.to_owned());
        let kanban = "@acme/kanban";
        let value = |body: &str| format!("[[value]]\n{body}\n");
        let values = |names: &str| {
            no(&format!(
                "declares `[[value]]` {names}, but plugins expose no values; give \"myself\" as \
                 an action parameter's `default`, or as an action that takes no argument"
            ))
        };
        let leaf_ident = |leaf: &str| {
            no(&format!(
                "has the leaf `{leaf}`, which is not an identifier; a config names a proto 2 \
                 plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*"
            ))
        };
        let leaf_reserved = |leaf: &str| {
            no(&format!(
                "has the leaf `{leaf}`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one"
            ))
        };
        let shared = |name: &str, first: &str, second: &str| {
            no(&format!(
                "declares `{name}` as both {first} and {second}; a plugin's kinds, actions, \
                 withables, handle types, enums and structs share one namespace"
            ))
        };
        let only_provider = no(
            "declares kinds, actions, withables, handle types, enums or structs, but its shape \
             is `companion`; only a `provider` provides them",
        );
        let not_pre_or_post = |when: &str| {
            no(&format!(
                "declares slot `on_claim` on kind `card` with {when}; a slot other than \
                 `on_run` runs `\"pre\"` or `\"post\"` the run"
            ))
        };
        let afkd_reserves = |name: &str, kind: &str, what: &str| {
            no(&format!(
                "declares handle type `{name}`, which afkd reserves for worker kind `{kind}`'s \
                 {what} type; name the handle type otherwise"
            ))
        };
        let handle_unset = |name: &str, how: &str| {
            no(&format!(
                "declares handle parameter `{name}` on action `move_to` {how}; a handle \
                 parameter takes no `default` or `values`: its argument is a handle the config \
                 passes"
            ))
        };
        let run_unset = |how: &str| {
            no(&format!(
                "declares run parameter `run` on action `note` {how}; a run parameter takes no \
                 `default` or `values`: its argument is the run its slot was passed"
            ))
        };
        let run = [("run", "afkd.Run")];
        let run_post = [("run", "afkd.Run"), ("outcome", "afkd.Outcome")];
        let withable = |name: &str| format!("[[withable]]\nname = \"{name}\"\n");
        let main_worker = kind("echoer", "worker", "main = true\n");
        let deep = kind("deep_think", "worker", "");
        let handles =
            handle("Card", &[("title", "str")]) + &handle("Pull_Request", &[("number", "int")]);
        let claiming = |body: &str| {
            handles.clone()
                + &kind(
                    "card",
                    "trigger",
                    &format!(
                        "claims = true\n{}{body}",
                        slot("on_run", "", &[("run", "afkd.Run"), ("card", "Card")])
                    ),
                )
        };
        let card = handle("Card", &[("title", "str")]);
        let first = param("card", "type = \"Card\"\nrequired = true");
        let mut rows: Vec<(String, &str, PluginShape, Result<(), String>)> = vec![
            // What a shape may declare.
            (kind("card", "trigger", ""), kanban, Companion, only_provider.clone()),
            (
                handle("Card", &[("title", "str")]),
                "@examples/web_ui",
                Companion,
                only_provider,
            ),
            (
                "[config]\n".into(),
                "@local/notes",
                ConfPack,
                no("declares a `[config]` table, but its shape is `conf-pack`; only a \
                    `companion` or a `provider` has a config file"),
            ),
            // A plugin exposes no values, so a `[[value]]` is refused whatever it holds and
            // whatever the shape, a conf pack included.
            (
                action("move_to", "") + &value("name = \"me\"\ntype = \"str\""),
                kanban,
                Provider,
                values("`me`"),
            ),
            (
                value("name = \"me\"\ntype = \"str\"") + &value("name = \"自分 ✓\""),
                kanban,
                Provider,
                values("`me`, `自分 ✓`"),
            ),
            (value("name = \"me\"\ntype = \"str\""), kanban, ConfPack, values("`me`")),
            (value("name = \"me\""), kanban, Companion, values("`me`")),
            // A nameless one is still malformed, so none is refused unnamed.
            (
                value("type = \"str\""),
                kanban,
                Provider,
                no("TOML parse error at line 7, column 1 7 | [[value]] missing field `name`"),
            ),
            // The leaf a config names a proto 2 plugin by.
            (String::new(), "@acme/kan-ban", Provider, leaf_ident("kan-ban")),
            (String::new(), "@acme/queue", Provider, leaf_reserved("queue")),
            (String::new(), "@acme/len", Provider, leaf_reserved("len")),
            (String::new(), "@acme/for", Provider, leaf_reserved("for")),
            (
                String::new(),
                "@acme/_",
                Provider,
                no("has the leaf `_`, the discard name; a config names a proto 2 plugin by its leaf"),
            ),
            // A keyword names nothing a config would spell.
            (
                kind("for", "trigger", ""),
                kanban,
                Provider,
                no("declares kind `for`, which is a keyword; a keyword cannot name a plugin's kind"),
            ),
            (
                action("return", ""),
                kanban,
                Provider,
                no("declares action `return`, which is a keyword; a keyword cannot name a \
                    plugin's action"),
            ),
            (
                withable("with"),
                kanban,
                Provider,
                no("declares withable `with`, which is a keyword; a keyword cannot name a \
                    plugin's withable"),
            ),
            (
                kind("card", "trigger", &setting("if", "type = \"bool\"")),
                kanban,
                Provider,
                no("declares setting `if` on kind `card`, which is a keyword; a keyword cannot \
                    name a plugin's setting"),
            ),
            (
                kind("fast", "worker", "[[kind.reply]]\nname = \"in\"\ntype = \"str\"\n"),
                kanban,
                Provider,
                no("declares reply field `in` on kind `fast`, which is a keyword; a keyword \
                    cannot name a plugin's reply field"),
            ),
            (
                action("move_to", &param("else", "type = \"str\"\nnamed_only = true")),
                kanban,
                Provider,
                no("declares parameter `else` on action `move_to`, which is a keyword; a \
                    keyword cannot name a plugin's parameter"),
            ),
            // A name is an identifier, and not the discard.
            (
                kind("card", "trigger", &setting("_", "type = \"str\"")),
                kanban,
                Provider,
                no("declares setting `_` on kind `card`, the discard name; it cannot name a \
                    plugin's setting"),
            ),
            (
                kind("pick-from", "trigger", ""),
                kanban,
                Provider,
                no("declares kind `pick-from`, which is not an identifier \
                    ([A-Za-z_][A-Za-z0-9_]*)"),
            ),
            (
                action("move to", ""),
                kanban,
                Provider,
                no("declares action `move to`, which is not an identifier \
                    ([A-Za-z_][A-Za-z0-9_]*)"),
            ),
            // Settings get the keyword rule only: afkd's own schemas use `jail`/`env`/
            // `queue` keys, and a plugin's worker or companion may too.
            (
                kind(
                    "fast",
                    "worker",
                    &["jail", "env", "queue"]
                        .map(|name| setting(name, "type = \"str\""))
                        .concat(),
                ),
                kanban,
                Provider,
                ok.clone(),
            ),
            (
                "[config]\n[[config.setting]]\nname = \"env\"\ntype = \"str\"\n".into(),
                "@acme/web",
                Companion,
                ok.clone(),
            ),
            // A trigger kind may not, for reference §10.2's reason: every service has the key
            // already, however it is passed.
            (
                trigger("card", &setting("work_dir", "type = \"str\"")),
                kanban,
                Provider,
                no("declares `work_dir` on kind `card`, a key every service has (reference \
                    §10.2); a trigger kind cannot redeclare it"),
            ),
            (
                trigger("card", &slot("on_start", "pre", &[])),
                kanban,
                Provider,
                no("declares `on_start` on kind `card`, a key every service has (reference \
                    §10.2); a trigger kind cannot redeclare it"),
            ),
            (
                kind("card", "trigger", "main = true\n") + &kind("fast", "worker", "main = true\n"),
                kanban,
                Provider,
                no("marks both kind `card` and kind `fast` main; a plugin has at most one main \
                    kind"),
            ),
            // Kinds, actions, withables, handle types, enums and structs share one namespace.
            (
                trigger("move_to", "") + &action("move_to", ""),
                kanban,
                Provider,
                shared("move_to", "a kind", "an action"),
            ),
            (
                action("lock", "") + &withable("lock"),
                kanban,
                Provider,
                shared("lock", "an action", "a withable"),
            ),
            (
                handle("Card", &[]) + &trigger("Card", ""),
                kanban,
                Provider,
                shared("Card", "a handle type", "a kind"),
            ),
            (
                handle("Card", &[]) + &action("Card", ""),
                kanban,
                Provider,
                shared("Card", "a handle type", "an action"),
            ),
            (
                handle("Card", &[]) + &handle("Card", &[("title", "str")]),
                kanban,
                Provider,
                no("declares handle type `Card` twice"),
            ),
            (
                trigger("card", "") + &kind("card", "worker", ""),
                kanban,
                Provider,
                no("declares kind `card` twice"),
            ),
            // A kind is held to its role.
            (
                kind("card", "tracker", ""),
                kanban,
                Provider,
                no("declares kind `card` with role `tracker`; a kind's role is `trigger` or \
                    `worker`"),
            ),
            (
                kind("fast", "worker", "claims = true\n"),
                kanban,
                Provider,
                no("declares worker kind `fast` with `claims`; only a trigger kind claims work"),
            ),
            (
                kind("fast", "worker", &slot("on_run", "", &run)),
                kanban,
                Provider,
                no("declares a slot on worker kind `fast`; only a trigger kind has slots"),
            ),
            (
                kind("card", "trigger", "[[kind.reply]]\nname = \"tokens\"\ntype = \"int\"\n"),
                kanban,
                Provider,
                no("declares a reply field on trigger kind `card`; only a worker kind replies"),
            ),
            (
                kind("fast", "worker", "[[kind.reply]]\nname = \"value\"\ntype = \"str\"\n"),
                kanban,
                Provider,
                no("declares reply field `value` on kind `fast`, which every reply has: the \
                    plugin's answer; a worker kind declares only the fields beyond it"),
            ),
            // A send's time is read off the agent, not the reply.
            (
                kind("fast", "worker", "[[kind.reply]]\nname = \"duration\"\ntype = \"int\"\n"),
                kanban,
                Provider,
                no("declares reply field `duration` on kind `fast`, which afkd reads off the \
                    agent: what its sends took this run"),
            ),
            // No reply has `error`: a failure is the call's `Err`.
            (
                kind("fast", "worker", "[[kind.reply]]\nname = \"error\"\ntype = \"str\"\n"),
                kanban,
                Provider,
                no("declares reply field `error` on kind `fast`, which no reply has: a failed \
                    call is the call's Err"),
            ),
            // No reply has `text`: the plugin's answer is the reply's value, read one way.
            (
                kind("fast", "worker", "[[kind.reply]]\nname = \"text\"\ntype = \"str\"\n"),
                kanban,
                Provider,
                no("declares reply field `text` on kind `fast`, which no reply has: a reply's \
                    answer is its value"),
            ),
            // The text type is `str`: a reply field typed `string` is refused with the rename.
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"summary\"\ntype = \"list[string]\"\n",
                ),
                kanban,
                Provider,
                no("declares reply field `summary` on kind `fast` with type `list[string]`; a \
                    type is int, float, bool, str, duration, time, list[T], map[str, T] or T?; \
                    write `list[str]`"),
            ),
            // A list is `list`: a reply field typed `List` is refused with the rename, whose
            // fix writes every retired word.
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"summary\"\ntype = \"List[string]\"\n",
                ),
                kanban,
                Provider,
                no("declares reply field `summary` on kind `fast` with type `List[string]`; a \
                    type is int, float, bool, str, duration, time, list[T], map[str, T] or T?; \
                    write `list[str]`"),
            ),
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"votes\"\ntype = \"map[str, int]\"\n",
                ),
                kanban,
                Provider,
                ok.clone(),
            ),
            // No reply has `ok`: a failure is the call's `Err`.
            (
                kind("fast", "worker", "[[kind.reply]]\nname = \"ok\"\ntype = \"bool\"\n"),
                kanban,
                Provider,
                no("declares reply field `ok` on kind `fast`, which no reply has: a failed call \
                    is the call's Err"),
            ),
            // Slots start `on_` and run `"pre"` or `"post"` the run, or are `on_run`.
            (
                trigger("card", &slot("claimed", "pre", &run)),
                kanban,
                Provider,
                no("declares slot `claimed` on kind `card`, which does not start `on_`; every \
                    slot does"),
            ),
            (
                trigger("card", &slot("on_claim", "during", &run)),
                kanban,
                Provider,
                not_pre_or_post("`when = \"during\"`"),
            ),
            (
                trigger("card", &slot("on_claim", "", &run)),
                kanban,
                Provider,
                not_pre_or_post("no `when`"),
            ),
            (
                kind("card", "trigger", &slot("on_run", "pre", &run)),
                kanban,
                Provider,
                no("declares slot `on_run` on kind `card` with a `when`; `on_run` is the run \
                    itself"),
            ),
            (
                trigger("card", &setting("on_claim", "type = \"str\"")),
                kanban,
                Provider,
                no("declares setting `on_claim` on kind `card`, which starts `on_`; a name \
                    starting `on_` is a slot, declared as `[[kind.slot]]`"),
            ),
            (
                trigger(
                    "card",
                    &(setting("board", "type = \"str\"")
                        + &slot("on_done", "post", &run_post)
                        + &slot("on_done", "post", &run_post)),
                ),
                kanban,
                Provider,
                no("declares `on_done` on kind `card` twice"),
            ),
            (
                trigger("card", &slot("on_run", "", &run)),
                kanban,
                Provider,
                no("declares `on_run` on kind `card` twice"),
            ),
            (
                trigger(
                    "card",
                    &(setting("board", "type = \"str\"") + &setting("board", "type = \"int\"")),
                ),
                kanban,
                Provider,
                no("declares `board` on kind `card` twice"),
            ),
            // A handle type may not take a name afkd gives a worker kind's agent or reply
            // type — but a worker kind that is not main gives no bare `Reply`, and a plugin
            // with no worker kind gives none at all.
            (
                handle("Reply", &[("body", "str")]) + &main_worker,
                kanban,
                Provider,
                afkd_reserves("Reply", "echoer", "reply"),
            ),
            (
                handle("Agent", &[]) + &main_worker,
                kanban,
                Provider,
                afkd_reserves("Agent", "echoer", "agent"),
            ),
            (
                handle("Deep_Think_Agent", &[]) + &main_worker + &deep,
                kanban,
                Provider,
                afkd_reserves("Deep_Think_Agent", "deep_think", "agent"),
            ),
            (handle("Reply", &[]) + &deep, kanban, Provider, ok.clone()),
            // `<leaf>.session(…)` is the call afkd makes a session with (§9.5), so no
            // action may take its name, on a plugin with worker kinds or without.
            (
                action("session", &param("card", "type = \"Card\"")) + &handle("Card", &[]),
                kanban,
                Provider,
                no(
                    "declares action `session`, which afkd provides as the call that makes a \
                     session; name the action otherwise",
                ),
            ),
            (
                action("session", "") + &main_worker,
                kanban,
                Provider,
                no(
                    "declares action `session`, which afkd provides as the call that makes a \
                     session; name the action otherwise",
                ),
            ),
            (action("sessions", ""), kanban, Provider, ok.clone()),
            // `<leaf>.agent(…)` and `<leaf>.<kind>_agent(…)` make agents (§9.1), so no action
            // may take the name of one, but an `_agent` name no worker kind makes is free.
            (
                action("agent", ""),
                kanban,
                Provider,
                no(
                    "declares action `agent`, which afkd provides as the call that makes an \
                     agent; name the action otherwise",
                ),
            ),
            (
                action("deep_think_agent", "") + &deep,
                kanban,
                Provider,
                no(
                    "declares action `deep_think_agent`, which afkd provides as the call that \
                     makes an agent of worker kind `deep_think`; name the action otherwise",
                ),
            ),
            (action("card_agent", "") + &deep, kanban, Provider, ok.clone()),
            (action("agents", "") + &main_worker, kanban, Provider, ok.clone()),
            // A withable is called as an action is, so it may take none of those names either.
            (
                withable("session"),
                kanban,
                Provider,
                no(
                    "declares withable `session`, which afkd provides as the call that makes a \
                     session; name the withable otherwise",
                ),
            ),
            (
                withable("agent"),
                kanban,
                Provider,
                no(
                    "declares withable `agent`, which afkd provides as the call that makes an \
                     agent; name the withable otherwise",
                ),
            ),
            (
                withable("deep_think_agent") + &deep,
                kanban,
                Provider,
                no(
                    "declares withable `deep_think_agent`, which afkd provides as the call that \
                     makes an agent of worker kind `deep_think`; name the withable otherwise",
                ),
            ),
            (withable("card_agent") + &deep, kanban, Provider, ok.clone()),
            (
                handle("Reply", &[]) + &handle("Agent", &[]),
                kanban,
                Provider,
                ok.clone(),
            ),
            // A slot or a callable's parameter names a handle type the plugin declares.
            (
                claiming(&slot("on_claim", "pre", &[("card", "Crad")])),
                kanban,
                Provider,
                no("declares parameter `card` on slot `on_claim` on kind `card` with type \
                    `Crad`; a slot parameter is afkd.Run, afkd.Outcome or a handle type it \
                    declares (Card, Pull_Request)"),
            ),
            (
                claiming(&slot("on_claim", "pre", &[("run", "Run"), ("card", "Card")])),
                kanban,
                Provider,
                no("declares parameter `run` on slot `on_claim` on kind `card` with type \
                    `Run`; a slot parameter is afkd.Run, afkd.Outcome or a handle type it \
                    declares (Card, Pull_Request)"),
            ),
            (
                handles.clone()
                    + &action("move_to", &param("card", "type = \"kanban.Card\"\nrequired = true")),
                kanban,
                Provider,
                no("declares parameter `card` on action `move_to` with type `kanban.Card`; a \
                    type is int, float, bool, str, duration, time, enum, list[T], map[str, T], T? \
                    or a handle type it declares (Card, Pull_Request)"),
            ),
            (
                handles.clone()
                    + "[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"card\"\n\
                       type = \"Issue\"\nrequired = true\n",
                kanban,
                Provider,
                no("declares parameter `card` on withable `lock` with type `Issue`; a type is \
                    int, float, bool, str, duration, time, enum, list[T], map[str, T], T? or a \
                    handle type it declares (Card, Pull_Request)"),
            ),
            // With no handle type declared, the slot names none and a param's types are the
            // value types.
            (
                kind(
                    "card",
                    "trigger",
                    &slot("on_run", "", &[("run", "afkd.Run"), ("card", "Card")]),
                ),
                kanban,
                Provider,
                no("declares parameter `card` on slot `on_run` on kind `card` with type `Card`; \
                    a slot parameter is afkd.Run, afkd.Outcome, or a handle type it declares, \
                    and it declares none"),
            ),
            (
                action("move_to", &param("list", "type = \"string\"\nrequired = true")),
                kanban,
                Provider,
                no("declares parameter `list` on action `move_to` with type `string`; a type is \
                    int, float, bool, str, duration, time, enum, list[T], map[str, T] or T?; write \
                    `str`"),
            ),
            (
                action("move_to", &param("weights", "type = \"Map[int]\"\nrequired = true")),
                kanban,
                Provider,
                no("declares parameter `weights` on action `move_to` with type `Map[int]`; a type \
                    is int, float, bool, str, duration, time, enum, list[T], map[str, T] or T?; \
                    write `map[str, int]`"),
            ),
            (
                action("move_to", &param("card", "type = \"Card\"\nrequired = true")),
                kanban,
                Provider,
                no("declares parameter `card` on action `move_to` with type `Card`; a type is \
                    int, float, bool, str, duration, time, enum, list[T], map[str, T] or T?"),
            ),
            // A handle parameter sits anywhere a parameter may, positional or named-only, a
            // withable's as an action's, and follows a parameter's rules.
            (
                card.clone()
                    + &action(
                        "move_to",
                        &(param("list", "type = \"str\"\nrequired = true") + &first),
                    ),
                kanban,
                Provider,
                Ok(()),
            ),
            (
                card.clone()
                    + &action(
                        "move_to",
                        &(first.clone() + &param("other", "type = \"Card\"\nrequired = true")),
                    ),
                kanban,
                Provider,
                Ok(()),
            ),
            (
                handles.clone()
                    + &action(
                        "move_to",
                        &(first.clone()
                            + &param("after", "type = \"Card\"\nnamed_only = true")
                            + &param(
                                "pull",
                                "type = \"Pull_Request\"\nnamed_only = true\nrequired = true",
                            )),
                    ),
                kanban,
                Provider,
                Ok(()),
            ),
            (
                card.clone()
                    + "[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"ttl\"\n\
                       type = \"duration\"\nrequired = true\n[[withable.param]]\nname = \"card\"\n\
                       type = \"Card\"\nrequired = true\n",
                kanban,
                Provider,
                Ok(()),
            ),
            (
                card.clone()
                    + &action("move_to", &param("card", "type = \"Card\"\ndefault = \"42\"")),
                kanban,
                Provider,
                handle_unset("card", "with a `default`"),
            ),
            (
                card.clone()
                    + &action(
                        "move_to",
                        &param("card", "type = \"Card\"\nnamed_only = true\nvalues = [\"A\"]"),
                    ),
                kanban,
                Provider,
                handle_unset("card", "with `values`"),
            ),
            // A run parameter is the run the calling slot was passed, so it takes nothing a
            // manifest could fill in, and only a parameter takes it.
            (
                action(
                    "note",
                    &param("run", "type = \"afkd.Run?\"\nnamed_only = true\ndefault = \"x\""),
                ),
                kanban,
                Provider,
                run_unset("with a `default`"),
            ),
            (
                action(
                    "note",
                    &param("run", "type = \"afkd.Run\"\nrequired = true\nvalues = [\"A\"]"),
                ),
                kanban,
                Provider,
                run_unset("with `values`"),
            ),
            (
                action("note", &param("run", "type = \"afkd.Run?\"")),
                kanban,
                Provider,
                no("declares positional parameter `run` on action `note` with neither \
                    `required` nor a `default`; only a named-only parameter may be optional"),
            ),
            (
                trigger("issue", &setting("run", "type = \"afkd.Run\"")),
                kanban,
                Provider,
                no("declares setting `run` on kind `issue` with type `afkd.Run`; a type is int, \
                    float, bool, str, duration, enum, list[T], map[str, T] or T?"),
            ),
            (
                handle("Card", &[("run", "afkd.Run")]),
                kanban,
                Provider,
                no("declares field `run` on handle `Card` with type `afkd.Run`; a type is int, \
                    float, bool, str, duration, time, list[T], map[str, T] or T?"),
            ),
            (
                "[[struct]]\nname = \"Stamp\"\nfield = [ { name = \"run\", type = \"afkd.Run\" } ]\n"
                    .to_owned(),
                kanban,
                Provider,
                no("declares field `run` on struct `Stamp` with type `afkd.Run`; a type is int, \
                    float, bool, str, duration, time, list[T], map[str, T], T? or a type it \
                    declares (Stamp)"),
            ),
            (
                action("note", "returns = \"afkd.Run\"\n"),
                kanban,
                Provider,
                no("declares action `note` returning type `afkd.Run`; a type is int, float, \
                    bool, str, duration, time, list[T], map[str, T] or T?"),
            ),
            (
                card.clone() + &action("move_to", &param("card", "type = \"Card\"")),
                kanban,
                Provider,
                no("declares positional parameter `card` on action `move_to` with neither \
                    `required` nor a `default`; only a named-only parameter may be optional"),
            ),
            (
                card.clone()
                    + &action(
                        "move_to",
                        &(param("after", "type = \"Card\"\nnamed_only = true") + &first),
                    ),
                kanban,
                Provider,
                no("declares positional parameter `card` on action `move_to` after named-only \
                    parameter `after`; named-only parameters come last"),
            ),
            (
                card.clone()
                    + &action(
                        "move_to",
                        &(param("list", "type = \"str\"\ndefault = \"Todo\"") + &first),
                    ),
                kanban,
                Provider,
                no("declares required parameter `card` on action `move_to` after defaulted \
                    parameter `list`; required positionals come first"),
            ),
            // A `returns` that names no type gets the fault every type a manifest writes gets,
            // listing the handle types it may name.
            (
                handles.clone() + &action("send", "returns = \"Mesage\"\n"),
                kanban,
                Provider,
                no("declares action `send` returning type `Mesage`; a type is int, float, bool, \
                    str, duration, time, list[T], map[str, T], T? or a handle type it declares \
                    (Card, Pull_Request)"),
            ),
            (
                action("send", "returns = \"Message\"\n"),
                "@acme/chat",
                Provider,
                no("declares action `send` returning type `Message`; a type is int, float, \
                    bool, str, duration, time, list[T], map[str, T] or T?"),
            ),
            (
                handles.clone() + &action("cards", "returns = \"list[Crad]\"\n"),
                kanban,
                Provider,
                no("declares action `cards` returning type `list[Crad]`; a type is int, float, \
                    bool, str, duration, time, list[T], map[str, T], T? or a handle type it \
                    declares (Card, Pull_Request)"),
            ),
            (
                handles.clone() + &action("cards", "returns = \"list[list[Card]]\"\n"),
                kanban,
                Provider,
                no("declares action `cards` returning type `list[list[Card]]`; a type is int, \
                    float, bool, str, duration, time, list[T], map[str, T], T? or a handle type \
                    it declares (Card, Pull_Request)"),
            ),
            (
                handles.clone() + &action("cards", "returns = \"List[Card]\"\n"),
                kanban,
                Provider,
                no("declares action `cards` returning type `List[Card]`; a type is int, float, \
                    bool, str, duration, time, list[T], map[str, T], T? or a handle type it \
                    declares (Card, Pull_Request); write `list[Card]`"),
            ),
            (
                action("messages", "returns = \"list[Message]\"\n"),
                "@acme/chat",
                Provider,
                no("declares action `messages` returning type `list[Message]`; a type is int, \
                    float, bool, str, duration, time, list[T], map[str, T] or T?"),
            ),
            // An action has no `values` for a one-off enum.
            (
                handles.clone() + &action("pick", "returns = \"enum\"\n"),
                kanban,
                Provider,
                no("declares action `pick` returning type `enum`; a type is int, float, bool, \
                    str, duration, time, list[T], map[str, T], T? or a handle type it declares \
                    (Card, Pull_Request)"),
            ),
            (
                card.clone() + &withable("lock") + "returns = \"list[Card]\"\n",
                kanban,
                Provider,
                no("declares withable `lock` with `returns`; only an action returns a handle"),
            ),
            (
                card.clone() + &withable("lock") + "returns = \"Card\"\n",
                kanban,
                Provider,
                no("declares withable `lock` with `returns`; only an action returns a handle"),
            ),
        ];
        // A parameter may use no reserved word at all — not even one that is no keyword.
        for word in ["len", "jail"] {
            rows.push((
                action("move_to", &param(word, "type = \"str\"\nrequired = true")),
                kanban,
                Provider,
                no(&format!(
                    "declares parameter `{word}` on action `move_to`, which is a reserved word; \
                     a parameter cannot use one"
                )),
            ));
        }
        for (tables, install, shape, want) in rows {
            let got = read(&format!("{HEADER}{tables}"), install, shape).map(|_| ());
            assert_eq!(got, want, "{install} ({shape:?}):\n{tables}");
        }
        // …and the reserved-word settings a worker may declare are its settings, kept.
        let worker = kind(
            "fast",
            "worker",
            &["jail", "env", "queue"]
                .map(|name| setting(name, "type = \"str\""))
                .concat(),
        );
        let read = read(&format!("{HEADER}{worker}"), kanban, Provider).expect("reads");
        assert_eq!(
            read.schema.workers["fast"].settings.names(),
            ["jail", "env", "queue"]
        );
    }

    #[test]
    fn an_action_returns_a_handle_type_it_declares() {
        let tables = format!(
            "{}{}{}{}{}",
            handle("Card", &[("title", "str")]),
            action(
                "create",
                &format!(
                    "returns = \"Card\"\n{}",
                    param("title", "type = \"str\"\nrequired = true")
                ),
            ),
            action(
                "archive",
                &param("card", "type = \"Card\"\nrequired = true")
            ),
            action(
                "cards",
                &format!(
                    "returns = \"list[Card]\"\n{}",
                    param("list", "type = \"str\"\nrequired = true")
                ),
            ),
            action(
                "link",
                &[
                    param("note", "type = \"str\"\nrequired = true"),
                    param("card", "type = \"Card\"\nrequired = true"),
                    param("to", "type = \"Card\"\nnamed_only = true"),
                ]
                .concat(),
            ),
        );
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("{tables} was refused: {problem}"));
        assert_eq!(
            read.schema.actions["create"].returns,
            Some(ParamType::Handle(handle_type("Card")))
        );
        assert_eq!(read.schema.actions["archive"].returns, None);
        assert_eq!(
            read.schema.actions["cards"].returns,
            Some(ParamType::Handle(Type::List(Box::new(handle_type("Card")))))
        );
        // A handle parameter after a value, and an optional one by name.
        assert_eq!(
            read.schema.actions["link"].params,
            [
                param_schema("note", ValueType::Str(StrRule::Any), false, true, None),
                handle_param("card", "Card"),
                ParamSchema {
                    named_only: true,
                    required: false,
                    ..handle_param("to", "Card")
                },
            ]
        );
        assert_eq!(
            read.listing,
            [
                "action kanban.create",
                "action kanban.archive",
                "action kanban.cards",
                "action kanban.link"
            ],
            "a returning action is listed as any other"
        );
    }

    #[test]
    fn an_action_returns_any_type_a_manifest_writes() {
        // A `returns` names any type a parameter takes but `enum`, which an action has no
        // `values` for, beside the handle types: a scalar, a time, a list or a map, optional or
        // not.
        let returning = [
            ("label", "str"),
            ("estimate", "int?"),
            ("opened", "time"),
            ("links", "list[str]"),
            ("tally", "map[str, int]"),
            ("spent", "duration"),
            ("ratio", "float?"),
            ("closed", "bool"),
        ];
        let tables = handle("Card", &[("title", "str")])
            + &returning
                .iter()
                .map(|(name, ty)| action(name, &format!("returns = \"{ty}\"\n")))
                .collect::<String>();
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("{tables} was refused: {problem}"));
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        let expected = [
            ("label", ValueType::string()),
            ("estimate", optional(int())),
            ("opened", ValueType::Time),
            ("links", ValueType::list(ValueType::string())),
            ("tally", ValueType::Map(Box::new(int()), MapKeys::Any)),
            ("spent", ValueType::Duration),
            ("ratio", optional(ValueType::Float)),
            ("closed", ValueType::Bool),
        ];
        for (action, ty) in expected {
            assert_eq!(
                read.schema.actions[action].returns,
                Some(ParamType::Value(ty)),
                "{action}"
            );
        }
    }

    #[test]
    fn an_action_takes_the_run_it_is_called_in() {
        // A run parameter is the run the calling slot was passed: named-only and optional, or
        // required at any place a parameter may sit, a withable's as an action's.
        let tables = [
            action(
                "note",
                &[
                    param("text", "type = \"str\"\nrequired = true"),
                    param("run", "type = \"afkd.Run?\"\nnamed_only = true"),
                ]
                .concat(),
            ),
            action(
                "stamp",
                &[
                    param("run", "type = \"afkd.Run\"\nrequired = true"),
                    param("text", "type = \"str\"\nrequired = true"),
                ]
                .concat(),
            ),
            "[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"run\"\n\
             type = \"afkd.Run?\"\nnamed_only = true\n"
                .to_owned(),
        ]
        .concat();
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("{tables} was refused: {problem}"));
        let run = |ty: Type, named_only: bool, required: bool| ParamSchema {
            name: "run".into(),
            ty: ParamType::Run(ty),
            named_only,
            required,
            default: None,
        };
        let text = || param_schema("text", ValueType::Str(StrRule::Any), false, true, None);
        let maybe_run = || run(Type::optional(Type::Run), true, false);
        assert_eq!(read.schema.actions["note"].params, [text(), maybe_run()]);
        assert_eq!(
            read.schema.actions["stamp"].params,
            [run(Type::Run, false, true), text()]
        );
        assert_eq!(read.schema.withables["lock"].params, [maybe_run()]);
        assert_eq!(
            maybe_run().ty.ty(),
            Type::optional(Type::Run),
            "a call checks the argument as the run a slot is passed, or nil"
        );
    }

    #[test]
    fn a_float_is_a_scalar_whose_default_is_a_toml_float() {
        let tables = format!(
            "{}{}",
            handle(
                "Card",
                &[("score", "float"), ("weights", "map[str, float]")]
            ),
            action(
                "rank",
                &format!(
                    "{}{}",
                    param("cutoffs", "type = \"list[float]\"\nrequired = true"),
                    param("by", "type = \"float\"\nnamed_only = true\ndefault = -0.92"),
                )
            ),
        );
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .expect("float types read");
        assert_eq!(
            read.schema.handles["Card"].fields,
            BTreeMap::from([
                ("score".into(), ValueType::Float),
                (
                    "weights".into(),
                    ValueType::Map(Box::new(ValueType::Float), MapKeys::Any)
                ),
            ])
        );
        let float = |value| Value::Float(Float::new(value).unwrap());
        assert_eq!(
            read.schema.actions["rank"].params,
            [
                param_schema(
                    "cutoffs",
                    ValueType::list(ValueType::Float),
                    false,
                    true,
                    None
                ),
                param_schema("by", ValueType::Float, true, false, Some(float(-0.92))),
            ]
        );
        // A whole-number default is an int, which a float never takes.
        assert_eq!(
            problem(&action(
                "rank",
                &param("by", "type = \"float\"\ndefault = 1")
            )),
            "declares parameter `by` on action `rank` with a `default` that is not of type \
             `float`"
        );
    }

    #[test]
    fn handle_types_are_declared_with_their_fields() {
        let read = read(
            &format!(
                "{HEADER}{}",
                handle(
                    "Card",
                    &[("title", "str"), ("labels", "list[str]"), ("votes", "int")]
                )
            ),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .expect("a handle type reads");
        let int = ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        assert_eq!(
            read.schema.handles,
            BTreeMap::from([(
                "Card".into(),
                HandleSchema {
                    fields: BTreeMap::from([
                        ("labels".into(), ValueType::list(ValueType::string())),
                        ("title".into(), ValueType::string()),
                        ("votes".into(), int),
                    ]),
                }
            )])
        );
        assert!(read.listing.is_empty(), "a handle type is no listed row");

        // A handle type is cased as a type, not only `Ada_Case` (§1.5).
        let tables = format!(
            "{HEADER}{}{}{}",
            handle("Http_request", &[]),
            handle("HTTPRequest", &[]),
            handle("HttpRequest", &[]),
        );
        let types = manifest::read(&tables, "@acme/kanban", PluginShape::Provider)
            .expect("handle types cased as a type read");
        assert_eq!(
            types
                .schema
                .handles
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["HTTPRequest", "HttpRequest", "Http_request"]
        );

        let cases = [
            (
                handle("Card", &[("id", "int")]),
                "declares field `id` on handle `Card`, which every handle has; a handle type \
                 declares only the fields beyond id and key",
            ),
            (
                handle("Card", &[("key", "str")]),
                "declares field `key` on handle `Card`, which every handle has; a handle type \
                 declares only the fields beyond id and key",
            ),
            (
                handle("Card", &[("title", "str"), ("title", "int")]),
                "declares field `title` on handle `Card` twice",
            ),
            (
                handle("Card", &[("in", "str")]),
                "declares field `in` on handle `Card`, which is a keyword; a keyword cannot \
                 name a plugin's field",
            ),
            (
                handle("Card", &[("title", "string")]),
                "declares field `title` on handle `Card` with type `string`; a type is int, \
                 float, bool, str, duration, time, list[T], map[str, T] or T?; write `str`",
            ),
            (
                handle("Card", &[("labels", "List[str]")]),
                "declares field `labels` on handle `Card` with type `List[str]`; a type is int, \
                 float, bool, str, duration, time, list[T], map[str, T] or T?; write `list[str]`",
            ),
            (
                handle("Card", &[("list", "enum")]),
                "declares field `list` on handle `Card` with type `enum`; a type is int, float, \
                 bool, str, duration, time, list[T], map[str, T] or T?",
            ),
            (
                handle("for", &[]),
                "declares handle type `for`, which is a keyword; a keyword cannot name a \
                 plugin's handle type",
            ),
            (
                handle("Pull-Request", &[]),
                "declares handle type `Pull-Request`, which is not an identifier \
                 ([A-Za-z_][A-Za-z0-9_]*)",
            ),
            (
                handle("card", &[]),
                "declares handle type `card`, which is not cased as a type; a type's name \
                 starts with a capital and holds a small letter: name it `Card`",
            ),
            (
                handle("pull_request", &[]),
                "declares handle type `pull_request`, which is not cased as a type; a type's \
                 name starts with a capital and holds a small letter: name it `Pull_Request`",
            ),
            (
                handle("MR", &[]),
                "declares handle type `MR`, which is not cased as a type; a type's name \
                 starts with a capital and holds a small letter: name it `Mr`",
            ),
            (
                handle("HTTP_REQUEST", &[]),
                "declares handle type `HTTP_REQUEST`, which is not cased as a type; a type's \
                 name starts with a capital and holds a small letter: name it `Http_Request`",
            ),
            (
                handle("HTTPREQUEST", &[]),
                "declares handle type `HTTPREQUEST`, which is not cased as a type; a type's \
                 name starts with a capital and holds a small letter: name it `Httprequest`",
            ),
            (
                handle("_1", &[]),
                "declares handle type `_1`, which is not cased as a type; a type's name \
                 starts with a capital and holds a small letter: start it with a letter",
            ),
            (
                handle("Error", &[("board", "str")]),
                "declares handle type `Error`, which afkd provides for every plugin as its \
                 actions' error type; name the handle type otherwise",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn slots_are_passed_the_run_once_it_exists_the_item_and_after_the_run_the_outcome() {
        let handles =
            handle("Card", &[("title", "str")]) + &handle("Pull_Request", &[("number", "int")]);
        let run = ("run", "afkd.Run");
        let card = ("card", "Card");
        let outcome = ("outcome", "afkd.Outcome");
        let on_run = slot("on_run", "", &[run, card]);
        // A claiming kind `card`, its `on_run` passed a `Card`, holding `body`.
        let claiming =
            |body: &str| kind("card", "trigger", &format!("claims = true\n{on_run}{body}"));
        // A kind `check` that claims nothing, its `on_run` passed the run, holding `body`.
        let unclaiming = |body: &str| {
            kind(
                "check",
                "trigger",
                &format!("{}{body}", slot("on_run", "", &[run])),
            )
        };
        let cases = [
            (
                claiming(&slot("on_claim", "pre", &[card, run])),
                "declares slot `on_claim` on kind `card` taking (card: kanban.Card, run: \
                 afkd.Run); afkd passes a slot run before the run of a claiming kind (its \
                 item's handle), and no run: none exists yet",
            ),
            (
                claiming(&slot("on_claim", "pre", &[run, card])),
                "declares slot `on_claim` on kind `card` taking (run: afkd.Run, card: \
                 kanban.Card); afkd passes a slot run before the run of a claiming kind (its \
                 item's handle), and no run: none exists yet",
            ),
            (
                claiming(&slot("on_claim", "pre", &[run, card, outcome])),
                "declares slot `on_claim` on kind `card` taking (run: afkd.Run, card: \
                 kanban.Card, outcome: afkd.Outcome); afkd passes a slot run before the run of \
                 a claiming kind (its item's handle), and no run: none exists yet",
            ),
            (
                claiming(&slot("on_claim", "pre", &[])),
                "declares slot `on_claim` on kind `card` taking no parameters; afkd passes a \
                 slot run before the run of a claiming kind (its item's handle), and no run: \
                 none exists yet",
            ),
            (
                unclaiming(&slot("on_check", "pre", &[run])),
                "declares slot `on_check` on kind `check` taking (run: afkd.Run); afkd passes \
                 no parameters to a slot run before the run of a kind that claims nothing: no \
                 run exists yet",
            ),
            (
                unclaiming(&slot("on_check", "pre", &[card])),
                "declares slot `on_check` on kind `check` taking (card: kanban.Card); afkd \
                 passes no parameters to a slot run before the run of a kind that claims \
                 nothing: no run exists yet",
            ),
            (
                claiming(&slot("on_done", "post", &[run, card])),
                "declares slot `on_done` on kind `card` taking (run: afkd.Run, card: \
                 kanban.Card); afkd passes a slot run after the run of a claiming kind \
                 (afkd.Run, its item's handle, afkd.Outcome)",
            ),
            (
                kind("check", "trigger", &slot("on_run", "", &[run, card])),
                "declares slot `on_run` on kind `check` taking (run: afkd.Run, card: \
                 kanban.Card); afkd passes `on_run` of a kind that claims nothing (afkd.Run)",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    &format!("claims = true\n{}", slot("on_run", "", &[run])),
                ),
                "declares slot `on_run` on kind `card` taking (run: afkd.Run); afkd passes \
                 `on_run` of a claiming kind (afkd.Run, its item's handle)",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    &format!("claims = true\n{}", slot("on_run", "", &[])),
                ),
                "declares slot `on_run` on kind `card` taking no parameters; afkd passes \
                 `on_run` of a claiming kind (afkd.Run, its item's handle)",
            ),
            (
                claiming(&slot(
                    "on_merged",
                    "post",
                    &[run, ("pr", "Pull_Request"), outcome],
                )),
                "declares slot `on_merged` on kind `card` passed kanban.Pull_Request, and slot \
                 `on_run` passed kanban.Card; every slot of a kind is passed its one item",
            ),
            (
                kind("pr", "trigger", "claims = true\n"),
                "declares trigger kind `pr` with no `on_run` slot; a trigger kind declares the \
                 signature of each run slot, `on_run` included",
            ),
            (
                claiming(&slot("on_claim", "pre", &[run, ("run", "Card")])),
                "declares parameter `run` on slot `on_claim` on kind `card` twice",
            ),
            (
                claiming(&slot("on_claim", "pre", &[("len", "afkd.Run"), card])),
                "declares parameter `len` on slot `on_claim` on kind `card`, which is a \
                 reserved word; a parameter cannot use one",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&format!("{handles}{tables}")), expected, "{tables}");
        }
        // A slot run before the run is passed the item of a claiming kind, and nothing of a
        // kind that claims nothing.
        let card_sig = SlotSig::new(
            Timing::PreRun,
            vec![SlotParam::new("card", handle_type("Card"))],
        );
        let accepted = [
            (
                claiming(&slot("on_claim", "pre", &[card])),
                "card",
                "on_claim",
                card_sig,
            ),
            (
                unclaiming(&slot("on_check", "pre", &[])),
                "check",
                "on_check",
                SlotSig::new(Timing::PreRun, Vec::new()),
            ),
        ];
        for (tables, kind, key, sig) in accepted {
            assert_eq!(
                pre_slot(&format!("{handles}{tables}"), kind, key),
                sig,
                "{tables}"
            );
        }
        // A stale `[[kind.hook]]` table is no slot, so its kind declares no `on_run`.
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                "[[kind.hook]]\nname = \"on_done\"\nwhen = \"post\"\n"
            )),
            "declares trigger kind `card` with no `on_run` slot; a trigger kind declares the \
             signature of each run slot, `on_run` included"
        );
    }

    #[test]
    fn a_setting_is_typed_and_its_default_fits() {
        let on_card = |rest: &str| problem(&kind("card", "trigger", &setting("pick_from", rest)));
        let cases = [
            (
                "type = \"text\"",
                "declares setting `pick_from` on kind `card` with type `text`; a type is int, \
                 float, bool, str, duration, enum, list[T], map[str, T] or T?",
            ),
            (
                "type = \"map[enum]\"\nvalues = [\"A\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `map[enum]` is not an enum",
            ),
            // A list holds a list, but `?` ends the whole type, never an item.
            (
                "type = \"list[list[int]?]\"",
                "declares setting `pick_from` on kind `card` with type `list[list[int]?]`; a \
                 type is int, float, bool, str, duration, enum, list[T], map[str, T] or T?",
            ),
            (
                "type = \"enum\"",
                "declares setting `pick_from` on kind `card` with type `enum` and no \
                 `values`; an enum lists its words",
            ),
            (
                "type = \"enum\"\nvalues = []",
                "declares setting `pick_from` on kind `card` with type `enum` and no \
                 `values`; an enum lists its words",
            ),
            (
                "type = \"enum\"\nvalues = [\"To Do\"]",
                "declares setting `pick_from` on kind `card` with enum word `To Do`, which is \
                 not an identifier; a config writes it bare",
            ),
            (
                "type = \"enum\"\nvalues = [\"Top\", \"Top\"]",
                "declares setting `pick_from` on kind `card` with enum word `Top` listed twice",
            ),
            (
                "type = \"enum\"\nvalues = [\"Top\", \"bottom\"]",
                "declares setting `pick_from` on kind `card` with enum word `bottom`, which is \
                 not Ada_Case; name it `Bottom`",
            ),
            (
                "type = \"list[enum]\"\nvalues = [\"in_review\"]",
                "declares setting `pick_from` on kind `card` with enum word `in_review`, which \
                 is not Ada_Case; name it `In_Review`",
            ),
            (
                "type = \"enum\"\nvalues = [\"_1\"]",
                "declares setting `pick_from` on kind `card` with enum word `_1`, which is not \
                 Ada_Case; start it with a letter",
            ),
            (
                "type = \"str\"\nvalues = [\"Top\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `str` is not an enum",
            ),
            (
                "type = \"string\"",
                "declares setting `pick_from` on kind `card` with type `string`; a type is int, \
                 float, bool, str, duration, enum, list[T], map[str, T] or T?; write `str`",
            ),
            (
                "type = \"list[string]\"\ndefault = [\"Backlog — 未着手\"]",
                "declares setting `pick_from` on kind `card` with type `list[string]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `list[str]`",
            ),
            (
                "type = \"map[str, string]\"",
                "declares setting `pick_from` on kind `card` with type `map[str, string]`; a type \
                 is int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `map[str, str]`",
            ),
            (
                "type = \"List[str]\"\ndefault = [\"Backlog — 未着手\"]",
                "declares setting `pick_from` on kind `card` with type `List[str]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `list[str]`",
            ),
            (
                "type = \"List[enum]\"\nvalues = [\"Top\"]",
                "declares setting `pick_from` on kind `card` with type `List[enum]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `list[enum]`",
            ),
            (
                "type = \"Map[string]\"",
                "declares setting `pick_from` on kind `card` with type `Map[string]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `map[str, str]`",
            ),
            (
                "type = \"Map[str]\"",
                "declares setting `pick_from` on kind `card` with type `Map[str]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `map[str, str]`",
            ),
            (
                "type = \"map[string]\"",
                "declares setting `pick_from` on kind `card` with type `map[string]`; a type is \
                 int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write \
                 `map[str, str]`",
            ),
            (
                "type = \"map[str]\"\ndefault = { \"日本\" = \"東京\" }",
                "declares setting `pick_from` on kind `card` with type `map[str]`; a map's type \
                 names its key and its value: write `map[str, str]`",
            ),
            (
                "type = \"map[list[int]]?\"",
                "declares setting `pick_from` on kind `card` with type `map[list[int]]?`; a map's \
                 type names its key and its value: write `map[str, list[int]]`",
            ),
            (
                "type = \"map[int, str]\"",
                "declares setting `pick_from` on kind `card` with type `map[int, str]`; a \
                 plugin's map is keyed by str: write `map[str, str]`",
            ),
            (
                "type = \"list[list[enum]]\"\nvalues = [\"Top\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `list[list[enum]]` is not an enum",
            ),
            (
                "type = \"Result[int, str]\"",
                "declares setting `pick_from` on kind `card` with type `Result[int, str]`; a \
                 type is int, float, bool, str, duration, enum, list[T], map[str, T] or T?",
            ),
            (
                "type = \"string\"\nvalues = [\"Top\"]",
                "declares setting `pick_from` on kind `card` with type `string`; a type is int, \
                 float, bool, str, duration, enum, list[T], map[str, T] or T?; write `str`",
            ),
            (
                "type = \"str\"\njitter = true",
                "declares setting `pick_from` on kind `card` with `jitter`, but its type is \
                 not `duration`",
            ),
            (
                "type = \"str\"\nrequired = true\ndefault = \"Backlog\"",
                "declares setting `pick_from` on kind `card` with both `required` and a \
                 `default`; a required key has no default",
            ),
            (
                "type = \"int\"\ndefault = \"3\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `int`",
            ),
            (
                "type = \"duration\"\ndefault = \"90\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `duration`",
            ),
            (
                "type = \"duration\"\ndefault = \"1m~3m\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `duration`",
            ),
            (
                "type = \"enum\"\nvalues = [\"Top\"]\ndefault = \"Bottom\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `enum`",
            ),
            (
                "type = \"list[int]\"\ndefault = [1, \"2\"]",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `list[int]`",
            ),
            (
                "type = \"str\"\nnamed_only = true",
                "declares setting `pick_from` on kind `card` with `named_only`; only a \
                 parameter is named-only",
            ),
        ];
        for (rest, expected) in cases {
            assert_eq!(on_card(rest), expected, "{rest}");
        }
    }

    #[test]
    fn parameters_follow_the_proc_order() {
        let cases = [
            (
                param("at", "type = \"str\"\nnamed_only = true")
                    + &param("list", "type = \"str\"\nrequired = true"),
                "declares positional parameter `list` on action `move_to` after named-only \
                 parameter `at`; named-only parameters come last",
            ),
            (
                param("at", "type = \"str\"\ndefault = \"Top\"")
                    + &param("list", "type = \"str\"\nrequired = true"),
                "declares required parameter `list` on action `move_to` after defaulted \
                 parameter `at`; required positionals come first",
            ),
            (
                param("list", "type = \"str\""),
                "declares positional parameter `list` on action `move_to` with neither \
                 `required` nor a `default`; only a named-only parameter may be optional",
            ),
            (
                param(
                    "ttl",
                    "type = \"duration\"\njitter = true\nnamed_only = true",
                ),
                "declares parameter `ttl` on action `move_to` with `jitter`; only a setting \
                 takes a jitter range",
            ),
            (
                param("list", "type = \"str\"\nrequired = true")
                    + &param("list", "type = \"int\"\nrequired = true"),
                "declares parameter `list` on action `move_to` twice",
            ),
        ];
        for (params, expected) in cases {
            assert_eq!(problem(&action("move_to", &params)), expected, "{params}");
        }
    }

    /// `@test/tracker`, the conformance cases' tracker, which declares enums and a struct of
    /// its own: its manifest, as the language's tests read it.
    const TRACKER: &str =
        include_str!("../../../lang/tests/conformance_plugins/@test/tracker/afkd-plugin.toml");

    #[test]
    fn enums_and_structs_are_read_into_the_schema() {
        // The manifest's `[[enum]]`s and `[[struct]]` are types of their own (reference §13.3),
        // which a handle field, a setting, a slot, an action's parameters and its `returns`
        // all name: one `EnumType` per enum, so every use of it is one type.
        let read = read(TRACKER, "@test/tracker", PluginShape::Provider)
            .unwrap_or_else(|problem| panic!("@test/tracker was refused: {problem}"));
        let words = |words: &[&str]| words.iter().map(ToString::to_string).collect();
        let priority = plugin_enum(
            "@test/tracker",
            "Priority",
            words(&["Urgent", "High", "Normal", "Low"]),
        );
        let state = plugin_enum(
            "@test/tracker",
            "State_Type",
            words(&["Backlog", "Started", "Completed"]),
        );
        let p = || ValueType::DeclaredEnum(Arc::clone(&priority));
        let text = |t: &str| Value::Str(t.into());
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        let workspace = StructSchema {
            install: "@test/tracker".into(),
            name: "Workspace".into(),
            fields: vec![
                StructField {
                    name: "api_key".into(),
                    ty: ValueType::string(),
                    default: None,
                    secret: true,
                },
                StructField {
                    name: "base_url".into(),
                    ty: ValueType::string(),
                    default: Some(text("https://tracker.example.com")),
                    secret: false,
                },
                StructField {
                    name: "watch".into(),
                    ty: ValueType::list(p()),
                    default: Some(Value::List(vec![text("Urgent")])),
                    secret: false,
                },
                StructField {
                    name: "team".into(),
                    ty: optional(ValueType::string()),
                    default: Some(Value::Nil),
                    secret: false,
                },
            ],
        };
        let table = StructTable::new("@test/tracker", [workspace]);
        let ws = || ValueType::PluginStruct(table.struct_type("Workspace").unwrap());
        let schema = &read.schema;
        assert_eq!(
            schema.enums,
            BTreeMap::from([
                ("Priority".to_owned(), Arc::clone(&priority)),
                ("State_Type".to_owned(), Arc::clone(&state)),
            ])
        );
        assert_eq!(schema.structs, table);
        assert_eq!(
            schema.handles["Issue"].fields,
            BTreeMap::from([
                ("title".to_owned(), ValueType::string()),
                ("priority".to_owned(), p()),
                ("state_type".to_owned(), ValueType::DeclaredEnum(state)),
                (
                    "weights".to_owned(),
                    ValueType::Map(Box::new(p()), MapKeys::Any)
                ),
                ("estimate".to_owned(), optional(int())),
                ("due".to_owned(), optional(ValueType::Time)),
            ])
        );
        let issue = &schema.triggers["issue"];
        let ws_type = Type::PluginStruct {
            install: "@test/tracker".into(),
            name: "Workspace".into(),
        };
        let issue_type = Type::Handle {
            install: "@test/tracker".into(),
            name: "Issue".into(),
        };
        // Every slot is passed the workspace, after the run and before the issue.
        assert_eq!(issue.slot_values, [("workspace".to_owned(), ws())]);
        assert_eq!(
            issue.on_run,
            [
                SlotParam::new("run", Type::Run),
                SlotParam::new("workspace", ws_type),
                SlotParam::new("issue", issue_type.clone()),
            ]
        );
        let ValueType::Slot(on_claim) = &issue.settings.key("on_claim").unwrap().ty else {
            panic!("on_claim is a slot");
        };
        assert_eq!(
            on_claim.shown(),
            "(workspace: tracker.Workspace, issue: tracker.Issue)"
        );
        assert_eq!(
            issue.settings.key("min_priority"),
            Some(&Key::new("min_priority", p()).default(text("Normal")))
        );
        assert_eq!(issue.settings.key("only").unwrap().ty, ValueType::list(p()));
        assert_eq!(issue.settings.key("workspace").unwrap().ty, ws());
        assert_eq!(
            issue.settings.key("assignee"),
            Some(&Key::new("assignee", optional(ValueType::string())))
        );
        // An action takes the plugin's types and returns them: a handle, a struct, a list of
        // an enum, a handle or `nil`.
        let returns = |action: &str| schema.actions[action].returns.clone();
        assert_eq!(
            returns("create"),
            Some(ParamType::Handle(issue_type.clone()))
        );
        assert_eq!(
            returns("find"),
            Some(ParamType::Handle(Type::optional(issue_type.clone())))
        );
        // An optional parameter is named-only and neither required nor defaulted, so a call
        // that leaves it out sends nothing; an optional handle is one of them.
        assert_eq!(
            schema.actions["lookup"].params[2..],
            [
                param_schema("title", optional(ValueType::string()), true, false, None),
                param_schema("estimate", optional(int()), true, false, None),
                param_schema("due", optional(ValueType::Time), true, false, None),
            ]
        );
        assert_eq!(
            schema.actions["relate"].params[1],
            ParamSchema {
                name: "parent".into(),
                ty: ParamType::Handle(Type::optional(issue_type)),
                named_only: true,
                required: false,
                default: None,
            }
        );
        assert_eq!(returns("me"), Some(ParamType::Value(ws())));
        assert_eq!(
            returns("ranks"),
            Some(ParamType::Value(ValueType::list(p())))
        );
        assert_eq!(returns("filter"), None);
        assert_eq!(
            schema.actions["create"].params[2],
            param_schema("priority", p(), true, false, Some(text("Normal")))
        );
        assert_eq!(
            schema.actions["filter"].params[1],
            param_schema("priorities", ValueType::list(p()), false, true, None)
        );
        assert_eq!(
            schema
                .config
                .as_ref()
                .and_then(|config| config.key("default_priority")),
            Some(&Key::new("default_priority", p()).default(text("Normal")))
        );
        // A type is no service, agent, action or withable: none is listed.
        assert_eq!(
            read.listing,
            [
                "service tracker",
                "action tracker.create",
                "action tracker.filter",
                "action tracker.me",
                "action tracker.ranks",
                "action tracker.weigh",
                "action tracker.lookup",
                "action tracker.relate",
                "action tracker.find",
            ]
        );
    }

    /// The types the optional and time tests declare: an enum, a struct holding a time, and
    /// a handle.
    const OPTIONAL_TYPES: &str =
        "[[enum]]\nname = \"Priority\"\nvalues = [\"Urgent\", \"Low\"]\n\n\
         [[struct]]\nname = \"Window\"\nfield = [\n\
           { name = \"start\", type = \"time\" },\n\
           { name = \"end\", type = \"time?\" },\n\
           { name = \"label\", type = \"str?\", default = \"Sprint — スプリント\" },\n\
           { name = \"token\", type = \"str?\", secret = true },\n\
         ]\n\n\
         [[handle]]\nname = \"Issue\"\nfield = [\n\
           { name = \"estimate\", type = \"int?\" },\n\
           { name = \"due\", type = \"time\" },\n\
           { name = \"seen\", type = \"list[time]?\" },\n\
           { name = \"priority\", type = \"Priority?\" },\n\
         ]\n";

    #[test]
    fn optional_and_time_types_read_where_a_manifest_writes_a_type() {
        // `T?` is a type wherever a manifest writes one, and `time` wherever a value is not read
        // at load: a handle's field, a struct's, a reply's, a parameter and a `returns`.
        let tables = format!(
            "{OPTIONAL_TYPES}\
             [[kind]]\nname = \"issue\"\nrole = \"trigger\"\nmain = true\nclaims = true\n\
             setting = [\n\
               {{ name = \"owner\", type = \"str?\" }},\n\
               {{ name = \"labels\", type = \"list[str]?\", default = [\"bug\"] }},\n\
               {{ name = \"mode\", type = \"enum?\", values = [\"Fast\", \"Slow\"] }},\n\
             ]\n\
             {}\
             [[kind]]\nname = \"scribe\"\nrole = \"worker\"\n\
             reply = [ {{ name = \"when\", type = \"time?\" }}, \
                       {{ name = \"ranks\", type = \"list[Priority]?\" }} ]\n\
             {}{}{}{}\
             [config]\n[[config.setting]]\nname = \"limit\"\ntype = \"int?\"\n",
            slot(
                "on_run",
                "",
                &[
                    ("run", "afkd.Run"),
                    ("priority", "Priority?"),
                    ("issue", "Issue")
                ]
            ),
            action(
                "plan",
                &format!(
                    "returns = \"Window?\"\n{}{}{}",
                    param("issue", "type = \"Issue\"\nrequired = true"),
                    param("at", "type = \"time\"\nrequired = true"),
                    param("parent", "type = \"Issue?\"\nnamed_only = true"),
                )
            ),
            action(
                "find",
                &format!(
                    "returns = \"Issue?\"\n{}",
                    param("key", "type = \"str\"\nrequired = true")
                )
            ),
            action(
                "rank",
                &format!(
                    "returns = \"list[Priority]?\"\n{}",
                    param("parent", "type = \"Issue?\"\nrequired = true")
                )
            ),
            action(
                "opened",
                &format!(
                    "returns = \"time\"\n{}",
                    param("issue", "type = \"Issue\"\nrequired = true")
                )
            ),
        );
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("{tables} was refused: {problem}"));
        let schema = &read.schema;
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        let priority = || ValueType::DeclaredEnum(Arc::clone(&schema.enums["Priority"]));
        let window = || ValueType::PluginStruct(schema.structs.struct_type("Window").unwrap());
        let issue = handle_type("Issue");

        // An optional's checked type is the optional of its own, so `nil`, a check and `??`
        // apply to it as to any `T?`.
        let checked = |ty: &ValueType| ty.ty().map(|ty| ty.to_string());
        assert_eq!(
            checked(&optional(ValueType::Time)).as_deref(),
            Some("time.Time?")
        );
        assert_eq!(
            checked(&optional(ValueType::list(ValueType::string()))).as_deref(),
            Some("list[str]?")
        );

        assert_eq!(
            schema.handles["Issue"].fields,
            BTreeMap::from([
                ("estimate".to_owned(), optional(int())),
                ("due".to_owned(), ValueType::Time),
                (
                    "seen".to_owned(),
                    optional(ValueType::list(ValueType::Time))
                ),
                ("priority".to_owned(), optional(priority())),
            ])
        );
        // A struct's optional field defaults to `nil`, or to the value its `default` writes; a
        // secret one may be optional.
        let fields: Vec<(&str, &ValueType, Option<&Value>, bool)> = schema.structs["Window"]
            .fields
            .iter()
            .map(|f| (f.name.as_str(), &f.ty, f.default.as_ref(), f.secret))
            .collect();
        assert_eq!(
            fields,
            [
                ("start", &ValueType::Time, None, false),
                ("end", &optional(ValueType::Time), Some(&Value::Nil), false),
                (
                    "label",
                    &optional(ValueType::string()),
                    Some(&Value::Str("Sprint — スプリント".into())),
                    false
                ),
                (
                    "token",
                    &optional(ValueType::string()),
                    Some(&Value::Nil),
                    true
                ),
            ]
        );
        let kind = &schema.triggers["issue"];
        assert_eq!(
            kind.settings.key("owner"),
            Some(&Key::new("owner", optional(ValueType::string())))
        );
        assert_eq!(
            kind.settings.key("labels"),
            Some(
                &Key::new("labels", optional(ValueType::list(ValueType::string())))
                    .default(Value::List(vec![Value::Str("bug".into())]))
            )
        );
        assert_eq!(
            kind.settings.key("mode"),
            Some(&Key::new(
                "mode",
                optional(ValueType::words(&["Fast", "Slow"]))
            ))
        );
        // A slot's value may be optional; its run and its item never are.
        assert_eq!(
            kind.slot_values,
            [("priority".to_owned(), optional(priority()))]
        );
        assert_eq!(
            kind.on_run[1],
            SlotParam::new("priority", optional(priority()).ty().unwrap())
        );
        assert_eq!(
            schema.workers["scribe"].reply,
            BTreeMap::from([
                ("when".to_owned(), optional(ValueType::Time)),
                ("ranks".to_owned(), optional(ValueType::list(priority()))),
            ])
        );
        let plan = &schema.actions["plan"];
        assert_eq!(plan.returns, Some(ParamType::Value(optional(window()))));
        assert_eq!(
            plan.params,
            [
                handle_param("issue", "Issue"),
                param_schema("at", ValueType::Time, false, true, None),
                ParamSchema {
                    name: "parent".into(),
                    ty: ParamType::Handle(Type::optional(issue.clone())),
                    named_only: true,
                    required: false,
                    default: None,
                },
            ]
        );
        assert_eq!(
            schema.actions["find"].returns,
            Some(ParamType::Handle(Type::optional(issue.clone())))
        );
        // An optional handle is an ordinary parameter: it may be the first, by position.
        let rank = &schema.actions["rank"];
        assert_eq!(
            rank.returns,
            Some(ParamType::Value(optional(ValueType::list(priority()))))
        );
        assert_eq!(
            rank.params,
            [ParamSchema {
                name: "parent".into(),
                ty: ParamType::Handle(Type::optional(issue)),
                named_only: false,
                required: true,
                default: None,
            }]
        );
        assert_eq!(
            schema
                .config
                .as_ref()
                .and_then(|config| config.key("limit")),
            Some(&Key::new("limit", optional(int())))
        );
        assert_eq!(
            schema.actions["opened"].returns,
            Some(ParamType::Value(ValueType::Time))
        );
    }

    #[test]
    fn a_manifest_refuses_an_optional_or_a_time_where_none_can_stand() {
        let claiming = |params: &[(&str, &str)]| {
            kind(
                "issue",
                "trigger",
                &format!("main = true\nclaims = true\n{}", slot("on_run", "", params)),
            )
        };
        let cases: Vec<(String, &str)> = vec![
            (
                handle("Card", &[("estimate", "int??")]),
                "declares field `estimate` on handle `Card` with type `int??`; a type is optional \
                 once: write `int?`",
            ),
            (
                handle("Card", &[("estimate", "list[int]???")]),
                "declares field `estimate` on handle `Card` with type `list[int]???`; a type is \
                 optional once: write `list[int]?`",
            ),
            // `?` ends the whole type, never a container's item.
            (
                handle("Card", &[("estimates", "list[int?]")]),
                "declares field `estimates` on handle `Card` with type `list[int?]`; a type is \
                 int, float, bool, str, duration, time, list[T], map[str, T], T? or a type it \
                 declares (Priority, Window)",
            ),
            (
                trigger("card", &setting("since", "type = \"time\"")),
                "declares setting `since` on kind `card` with type `time`; a setting is read at \
                 load, when no time.Time exists",
            ),
            (
                trigger("card", &setting("window", "type = \"Window?\"")),
                "declares setting `window` on kind `card` with type `Window?`, whose field \
                 `start` holds a time; a setting is read at load, when no time.Time exists",
            ),
            (
                "[config]\n[[config.setting]]\nname = \"since\"\ntype = \"list[time]?\"\n"
                    .to_owned(),
                "declares config setting `since` with type `list[time]?`; a setting is read at \
                 load, when no time.Time exists",
            ),
            // A setting's type list leaves out the time it cannot be.
            (
                trigger("card", &setting("since", "type = \"timestamp\"")),
                "declares setting `since` on kind `card` with type `timestamp`; a type is int, \
                 float, bool, str, duration, enum, list[T], map[str, T], T? or a type it declares \
                 (Priority, Window)",
            ),
            (
                action(
                    "relate",
                    &param(
                        "parent",
                        "type = \"Issue?\"\nnamed_only = true\ndefault = \"ENG-1\"",
                    ),
                ),
                "declares handle parameter `parent` on action `relate` with a `default`; a \
                 handle parameter takes no `default` or `values`: its argument is a handle the \
                 config passes",
            ),
            (
                action("relate", &param("parent", "type = \"Issue?\"")),
                "declares positional parameter `parent` on action `relate` with neither \
                 `required` nor a `default`; only a named-only parameter may be optional",
            ),
            (
                action(
                    "relate",
                    &format!(
                        "{}{}",
                        param("parent", "type = \"Issue?\"\nnamed_only = true"),
                        param("title", "type = \"str\"\nrequired = true"),
                    ),
                ),
                "declares positional parameter `title` on action `relate` after named-only \
                 parameter `parent`; named-only parameters come last",
            ),
            (
                action("plan", "returns = \"time??\"\n"),
                "declares action `plan` returning type `time??`; a type is optional once: write \
                 `time?`",
            ),
            (
                action("plan", "returns = \"Issue??\"\n"),
                "declares action `plan` returning type `Issue??`; a type is optional once: write \
                 `Issue?`",
            ),
            (
                "[[struct]]\nname = \"Due\"\n\
                 field = [ { name = \"at\", type = \"time\", default = 0 } ]\n"
                    .to_owned(),
                "declares field `at` on struct `Due` with a `default` that is not of type `time`",
            ),
            (
                claiming(&[("run", "afkd.Run?"), ("issue", "Issue")]),
                "declares parameter `run` on slot `on_run` on kind `issue` with type \
                 `afkd.Run?`; afkd always passes a slot its run, its outcome and its item, so \
                 none of them is optional",
            ),
            (
                claiming(&[("run", "afkd.Run"), ("issue", "Issue?")]),
                "declares parameter `issue` on slot `on_run` on kind `issue` with type `Issue?`; \
                 afkd always passes a slot its run, its outcome and its item, so none of them is \
                 optional",
            ),
        ];
        for (tables, expected) in cases {
            let tables = format!("{OPTIONAL_TYPES}{tables}");
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_manifest_refuses_what_its_own_types_cannot_be() {
        // The refusals of a plugin's own types that no conformance case reaches, each naming
        // the table and the rule.
        let types = format!(
            "[[enum]]\nname = \"Priority\"\nvalues = [\"Urgent\", \"Low\"]\n\n\
             [[struct]]\nname = \"Workspace\"\nfield = [ {}, {} ]\n",
            "{ name = \"api_key\", type = \"str\", secret = true }",
            "{ name = \"base_url\", type = \"str\", default = \"https://tracker.example.com\" }"
        );
        let claiming = |slots: &str| {
            format!(
                "{}{}",
                handle("Issue", &[("title", "str")]),
                kind(
                    "issue",
                    "trigger",
                    &format!("main = true\nclaims = true\n{slots}")
                )
            )
        };
        let worker = |reply: &str| {
            kind(
                "scribe",
                "worker",
                &format!("main = true\nreply = [ {reply} ]\n"),
            )
        };
        let run_issue_done = [
            ("run", "afkd.Run"),
            ("issue", "Issue"),
            ("outcome", "afkd.Outcome"),
        ];
        let cases: Vec<(String, &str)> = vec![
            (
                "[config]\n[[config.setting]]\nname = \"workspace\"\ntype = \"Workspace\"\n"
                    .to_owned(),
                "declares config setting `workspace` with type `Workspace`, a struct; a plugin's \
                 settings file imports nothing, so no struct can be written there",
            ),
            (
                action(
                    "weigh",
                    &param("weights", "type = \"map[str, Workspace]\"\nrequired = true"),
                ),
                "declares parameter `weights` on action `weigh` with type `map[str, Workspace]`; a \
                 map's values are scalars or an enum's members",
            ),
            (
                worker("{ name = \"account\", type = \"Workspace\" }"),
                "declares reply field `account` on kind `scribe` with type `Workspace`, whose \
                 field `api_key` is secret; a reply is the agent's answer, never a credential",
            ),
            // A secret nested in a struct, in a list of them or below the reply field, is held
            // against the reply field by its path.
            (
                format!(
                    "[[struct]]\nname = \"Account\"\nfield = [ {} ]\n{}",
                    "{ name = \"owners\", type = \"list[list[Workspace]]\" }",
                    worker("{ name = \"account\", type = \"Account?\" }")
                ),
                "declares reply field `account` on kind `scribe` with type `Account?`, whose \
                 field `owners.api_key` is secret; a reply is the agent's answer, never a \
                 credential",
            ),
            // A struct that reaches itself with no `?` or `list` on the way has no value.
            (
                "[[struct]]\nname = \"Node\"\nfield = [ { name = \"next\", type = \"Node\" } ]\n"
                    .to_owned(),
                "declares struct `Node` that reaches itself through `next` with no `?` or \
                 `list` on the way; no finite value of it exists: make a field of the cycle \
                 `T?` or `list[T]`",
            ),
            (
                "[[struct]]\nname = \"Ring\"\nfield = [ { name = \"next\", type = \"Link\" } ]\n\n\
                 [[struct]]\nname = \"Link\"\nfield = [ { name = \"back\", type = \"Ring\" } ]\n"
                    .to_owned(),
                "declares struct `Ring` that reaches itself through `next.back` with no `?` or \
                 `list` on the way; no finite value of it exists: make a field of the cycle \
                 `T?` or `list[T]`",
            ),
            // A default on a field that holds a struct could cycle, so there is none.
            (
                "[[struct]]\nname = \"Account\"\nfield = [ \
                 { name = \"owner\", type = \"Workspace\", default = { api_key = \"k\" } } ]\n"
                    .to_owned(),
                "declares field `owner` on struct `Account` with a `default`, but its type \
                 `Workspace` holds a struct; a field that holds a struct has no default, and an \
                 optional one is `nil` when a literal leaves it out",
            ),
            (
                "[[struct]]\nname = \"Account\"\nfield = [ \
                 { name = \"peers\", type = \"list[Account]\", default = [] } ]\n"
                    .to_owned(),
                "declares field `peers` on struct `Account` with a `default`, but its type \
                 `list[Account]` holds a struct; a field that holds a struct has no default, \
                 and an optional one is `nil` when a literal leaves it out",
            ),
            // A struct's field is never a handle, nor a setting of a plugin a struct.
            (
                format!(
                    "{}[[struct]]\nname = \"Account\"\nfield = [ {} ]\n",
                    handle("Issue", &[("title", "str")]),
                    "{ name = \"issue\", type = \"list[Issue]\" }"
                ),
                "declares field `issue` on struct `Account` with type `list[Issue]`, a list of \
                 handles; a struct's field is never a handle",
            ),
            (
                claiming(&format!(
                    "{}{}",
                    slot(
                        "on_run",
                        "",
                        &[
                            ("run", "afkd.Run"),
                            ("workspace", "Workspace"),
                            ("issue", "Issue")
                        ]
                    ),
                    slot("on_done", "post", &run_issue_done),
                )),
                "declares slot `on_done` on kind `issue` passed none, and slot `on_run` passed \
                 (workspace: kanban.Workspace); every slot of a kind is passed the same values",
            ),
            (
                claiming(&slot(
                    "on_run",
                    "",
                    &[
                        ("workspace", "Workspace"),
                        ("run", "afkd.Run"),
                        ("issue", "Issue"),
                    ],
                )),
                "declares slot `on_run` on kind `issue` taking (workspace: kanban.Workspace, run: \
                 afkd.Run, issue: kanban.Issue); afkd passes a slot its values after the run and \
                 before its item",
            ),
            (
                claiming(&slot(
                    "on_run",
                    "",
                    &[
                        ("run", "afkd.Run"),
                        ("weights", "map[str, Workspace]"),
                        ("issue", "Issue"),
                    ],
                )),
                "declares parameter `weights` on slot `on_run` on kind `issue` with type \
                 `map[str, Workspace]`; a map's values are scalars or an enum's members",
            ),
            (
                action(
                    "triage",
                    &param("p", "type = \"Priority\"\nvalues = [\"Urgent\"]\nrequired = true"),
                ),
                "declares parameter `p` on action `triage` with `values`, but its type \
                 `Priority` is not `enum`; a declared enum's members are its `[[enum]]`'s \
                 `values`",
            ),
            (
                action("count", "returns = \"Workspce\"\n"),
                "declares action `count` returning type `Workspce`; a type is int, float, bool, \
                 str, duration, time, list[T], map[str, T], T? or a type it declares (Priority, \
                 Workspace)",
            ),
            (
                format!(
                    "{}{}",
                    handle("Issue", &[("title", "str")]),
                    action("open", "returns = \"list[Isue]\"\n")
                ),
                "declares action `open` returning type `list[Isue]`; a type is int, float, bool, \
                 str, duration, time, list[T], map[str, T], T? or a type it declares (Issue, \
                 Priority, Workspace)",
            ),
            (
                "[[struct]]\nname = \"Account\"\n\
                 field = [ { name = \"watch\", type = \"list[Priority]\", default = [\"Later\"] } ]\n"
                    .to_owned(),
                "declares field `watch` on struct `Account` with a `default` that is not of type \
                 `list[Priority]`",
            ),
            (
                "[[enum]]\nname = \"Error\"\nvalues = [\"Lost\"]\n".to_owned(),
                "declares enum `Error`, which afkd provides for every plugin as its actions' \
                 error type; name the enum otherwise",
            ),
            (
                format!(
                    "[[struct]]\nname = \"Reply\"\nfield = [ {} ]\n{}",
                    "{ name = \"text\", type = \"str\" }",
                    worker("{ name = \"verdict\", type = \"str\" }")
                ),
                "declares struct `Reply`, which afkd reserves for worker kind `scribe`'s reply \
                 type; name the struct otherwise",
            ),
        ];
        for (tables, expected) in cases {
            let tables = format!("{types}{tables}");
            assert_eq!(problem(&tables), expected, "{tables}");
        }
        // Only a provider declares types of its own, as only one declares handle types.
        assert_eq!(
            problem_as(&types, "@acme/kanban", PluginShape::Companion),
            "declares kinds, actions, withables, handle types, enums or structs, but its shape \
             is `companion`; only a `provider` provides them"
        );
    }

    #[test]
    fn a_plugins_structs_nest_and_its_lists_hold_lists() {
        // A struct's or a handle's field may be one of the plugin's structs, its own included,
        // bare, optional or in a list; a struct is known before it is declared; and a list holds
        // a list wherever a type is written: a parameter, a `returns`, a setting.
        let tables = format!(
            "[[struct]]\nname = \"Message\"\nfield = [\n\
               {{ name = \"text\", type = \"str\" }},\n\
               {{ name = \"chat\", type = \"Chat\" }},\n\
               {{ name = \"reply_to_message\", type = \"Message?\" }},\n\
               {{ name = \"photo\", type = \"list[PhotoSize]?\" }},\n\
             ]\n\n\
             [[struct]]\nname = \"Chat\"\nfield = [\n\
               {{ name = \"id\", type = \"int\" }},\n\
               {{ name = \"pinned\", type = \"Message?\" }},\n\
             ]\n\n\
             [[struct]]\nname = \"PhotoSize\"\nfield = [ {{ name = \"file_id\", type = \"str\" }} ]\n\n\
             [[struct]]\nname = \"Button\"\nfield = [ {{ name = \"text\", type = \"str\" }} ]\n\n\
             {}{}{}{}",
            handle("Update", &[("message", "Message")]),
            kind(
                "update",
                "trigger",
                &format!(
                    "main = true\nclaims = true\n{}{}",
                    setting("keyboard", "type = \"list[list[Button]]?\""),
                    slot("on_run", "", &[("run", "afkd.Run"), ("update", "Update")])
                )
            ),
            action(
                "send",
                &param("keyboard", "type = \"list[list[Button]]\"\nrequired = true")
            ),
            action(
                "photos",
                &format!(
                    "returns = \"list[list[PhotoSize]]\"\n{}",
                    param("id", "type = \"str\"\nrequired = true")
                )
            ),
        );
        let read = read(
            &format!("{HEADER}{tables}"),
            "@acme/kanban",
            PluginShape::Provider,
        )
        .unwrap_or_else(|problem| panic!("{tables} was refused: {problem}"));
        let schema = &read.schema;
        let message = schema.structs.struct_type("Message").unwrap();
        let reply = message.named_field_type("reply_to_message").unwrap();
        assert_eq!(
            reply,
            optional(ValueType::PluginStruct(message.clone())),
            "a struct's own type is the type of its reply, however far it is walked"
        );
        assert_eq!(
            message.named_field_type("chat"),
            Some(ValueType::PluginStruct(
                schema.structs.struct_type("Chat").unwrap()
            ))
        );
        assert_eq!(
            message.named_field_type("photo"),
            Some(optional(ValueType::list(ValueType::PluginStruct(
                schema.structs.struct_type("PhotoSize").unwrap()
            ))))
        );
        // The stored field names the struct by reference, which holds no struct.
        assert_eq!(
            message.field("chat").map(|field| &field.ty),
            Some(&ValueType::StructRef {
                install: "@acme/kanban".into(),
                name: "Chat".into()
            })
        );
        assert_eq!(
            schema.handles["Update"].fields["message"],
            ValueType::PluginStruct(message)
        );
        let button = || ValueType::PluginStruct(schema.structs.struct_type("Button").unwrap());
        let keyboard = ValueType::list(ValueType::list(button()));
        assert_eq!(
            schema.actions["send"].params[0].ty,
            ParamType::Value(keyboard.clone())
        );
        assert_eq!(
            schema.triggers["update"].settings.key("keyboard"),
            Some(&Key::new("keyboard", optional(keyboard)))
        );
        assert_eq!(
            schema.actions["photos"].returns,
            Some(ParamType::Value(ValueType::list(ValueType::list(
                ValueType::PluginStruct(schema.structs.struct_type("PhotoSize").unwrap())
            ))))
        );
        assert_eq!(
            schema.actions["photos"].returns.as_ref().map(ParamType::ty),
            Some(Type::List(Box::new(Type::List(Box::new(
                Type::PluginStruct {
                    install: "@acme/kanban".into(),
                    name: "PhotoSize".into(),
                }
            )))))
        );
    }
}
