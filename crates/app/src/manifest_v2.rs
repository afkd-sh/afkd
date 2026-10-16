//! The proto 2 plugin manifest (ADR-0083, lang-v2 §16.2-§16.4), as the app reads it: the
//! format and its rules are [`afkd_lang::manifest`]'s, which reads the typed tables into
//! the checker's [`PluginSchema`]. The app adds what only it needs: a companion's
//! `[config]` as the v1 `plugin NAME { … }` block's vocabulary.

use afkd_lang::manifest;
use afkd_lang::{PluginSchema, PluginShape, ValueType};

use crate::plugins::Shape;

/// A proto 2 manifest, read.
#[derive(Debug)]
pub(crate) struct V2 {
    /// What a v2 config's checker reads.
    pub(crate) schema: PluginSchema,
    /// What `afkd plugins` lists, each worded as a config writes it: `service kanban`,
    /// `agent kanban.fast`, `action kanban.move_to`.
    pub(crate) listing: Vec<String>,
    /// The names of the `[[value]]` tables it still declares, which are not read: a
    /// plugin exposes no values ([`manifest::Manifest::ignored_values`]).
    pub(crate) ignored_values: Vec<String>,
    /// A companion's `[config]` as the v1 `plugin NAME { … }` block's vocabulary, so a v1
    /// config still runs a proto 2 companion.
    pub(crate) config_vocab: Option<ConfigVocab>,
}

/// A companion's typed `[config]` folded into the four v1 vocabulary lists.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ConfigVocab {
    pub(crate) settings: Vec<String>,
    pub(crate) required: Vec<String>,
    /// The `list[…]`-typed settings.
    pub(crate) repeatable: Vec<String>,
    /// The `duration`-typed settings.
    pub(crate) durations: Vec<String>,
}

/// Read the v2 tables of the manifest `text` of plugin `install` (`@scope/leaf`), whose
/// header declares `shape`, or return the one-line problem that refuses it.
pub(crate) fn read(text: &str, install: &str, shape: Shape) -> Result<V2, String> {
    let shape = match shape {
        Shape::Provider => PluginShape::Provider,
        Shape::Companion => PluginShape::Companion,
        Shape::ConfPack => PluginShape::ConfPack,
    };
    let read = manifest::read(text, install, shape)?;
    let config_vocab = match &read.schema.config {
        Some(config) => {
            let mut vocab = ConfigVocab::default();
            for key in &config.keys {
                vocab.settings.push(key.name.clone());
                if key.required {
                    vocab.required.push(key.name.clone());
                }
                match key.ty {
                    ValueType::List(_) => vocab.repeatable.push(key.name.clone()),
                    ValueType::Duration => vocab.durations.push(key.name.clone()),
                    _ => {}
                }
            }
            Some(vocab)
        }
        // A companion without `[config]` takes an empty v1 block, as under proto 1.
        None if shape == PluginShape::Companion => Some(ConfigVocab::default()),
        None => None,
    };
    Ok(V2 {
        schema: read.schema,
        listing: read.listing,
        ignored_values: read.ignored_values,
        config_vocab,
    })
}

/// A realistic proto 2 provider manifest declaring `name`: [`tests::KANBAN`]'s tables under
/// a provider header, shared by the tests of discovery, install and the v2 config load so
/// they all read the one plugin.
#[cfg(test)]
pub(crate) fn kanban_fixture(name: &str) -> String {
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
         source = \"https://example.com/afkd-kanban\"\nexec = \"afkd-kanban\"\n{}",
        tests::KANBAN
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use afkd_lang::schema::{
        CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType, SlotParam,
        SlotSig, Timing,
    };
    use afkd_lang::types::Type;
    use afkd_lang::{Entries, Float, Schema, Value};

    use super::*;

    /// The header every fixture shares; `read` sees only the tables after it.
    const HEADER: &str = "name = \"@acme/kanban\"\nversion = \"0.1.0\"\nproto = 2\n\
                          shape = \"provider\"\nsource = \"https://example.com/afkd-kanban\"\n\
                          exec = \"afkd-kanban\"\n";

    /// A realistic provider: two handle types, one with its fields inline and one with
    /// `[[handle.field]]` tables; a claiming main trigger with typed settings of every shape
    /// (a wide-glyph default among them) and slots either side of the run, each passed a
    /// `Card`; a second claiming trigger passed a `Pull_Request`; a worker with reply fields;
    /// an action taking a `Card` first, then positional and named-only params; and a
    /// withable taking a `Card`.
    pub(super) const KANBAN: &str = r#"
[[handle]]
name = "Card"
field = [ { name = "title", type = "string" }, { name = "url", type = "string" } ]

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
  type = "string"
  required = true

  [[kind.setting]]
  name = "discuss_with"
  type = "enum"
  values = ["owner", "anyone"]
  default = "owner"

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
  type = "string"
  default = "Revue — 監視 ✓"

  [[kind.setting]]
  name = "labels"
  type = "list[enum]"
  values = ["bug", "chore"]
  default = ["bug"]

  [[kind.setting]]
  name = "limits"
  type = "map[int]"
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
  type = "string"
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
  values = ["small", "large"]

  [[kind.reply]]
  name = "tokens"
  type = "int"

  [[kind.reply]]
  name = "labels"
  type = "list[string]"

[[action]]
name = "move_to"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "list"
  type = "string"
  required = true

  [[action.param]]
  name = "at"
  type = "enum"
  values = ["top", "bottom"]
  named_only = true
  default = "top"

  [[action.param]]
  name = "note"
  type = "string"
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

    fn kanban() -> V2 {
        read(
            &kanban_fixture("@acme/kanban"),
            "@acme/kanban",
            Shape::Provider,
        )
        .unwrap_or_else(|problem| panic!("the kanban manifest reads: {problem}"))
    }

    /// The problem `read` refuses `tables` with, under the provider header.
    fn problem(tables: &str) -> String {
        problem_as(tables, "@acme/kanban", Shape::Provider)
    }

    fn problem_as(tables: &str, install: &str, shape: Shape) -> String {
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
            Shape::Provider,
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
                Key::new("discuss_with", ValueType::words(&["owner", "anyone"]))
                    .default(Value::Str("owner".into())),
                Key::new("min_age", ValueType::Duration)
                    .jitter()
                    .default(Value::Duration(90 * 60_000)),
                Key::new("settle", ValueType::Duration).default(Value::Duration(30_000)),
                Key::new("review_list", ValueType::string())
                    .default(Value::Str("Revue — 監視 ✓".into())),
                Key::new(
                    "labels",
                    ValueType::list(ValueType::words(&["bug", "chore"])),
                )
                .default(Value::List(vec![Value::Str("bug".into())])),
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
        };
        let fast = KindSchema {
            settings: Schema::new(vec![Key::new(
                "tier",
                ValueType::words(&["small", "large"]),
            )]),
            on_run: Vec::new(),
            claims: false,
            reply: BTreeMap::from([
                ("labels".into(), ValueType::list(ValueType::string())),
                ("tokens".into(), int()),
            ]),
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
                            ValueType::words(&["top", "bottom"]),
                            true,
                            false,
                            Some(Value::Str("top".into())),
                        ),
                        param_schema("note", ValueType::string(), true, false, None),
                    ],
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
        assert_eq!(read.config_vocab, None);
        assert!(read.ignored_values.is_empty());
    }

    #[test]
    fn a_main_worker_is_listed_as_the_bare_leaf() {
        let read = read(
            &format!("{HEADER}{}", kind("fast", "worker", "main = true\n")),
            "@local/kanban",
            Shape::Provider,
        )
        .expect("a main worker reads");
        assert_eq!(read.schema.main.as_deref(), Some("fast"));
        assert_eq!(read.listing, ["agent kanban"]);
    }

    #[test]
    fn a_companion_config_is_typed_and_folds_into_the_v1_vocabulary() {
        let tables = "[config]\n\
            [[config.setting]]\nname = \"port\"\ntype = \"int\"\ndefault = 8770\n\
            [[config.setting]]\nname = \"token\"\ntype = \"string\"\nrequired = true\n\
            [[config.setting]]\nname = \"allow\"\ntype = \"list[string]\"\n\
            [[config.setting]]\nname = \"refresh\"\ntype = \"duration\"\ndefault = \"30s\"\n\
            [[config.setting]]\nname = \"env\"\ntype = \"map[string]\"\n";
        let read = read(
            &format!("{HEADER}{tables}"),
            "@examples/web_ui",
            Shape::Companion,
        )
        .expect("a companion config reads");
        let config = read.schema.config.expect("the config schema");
        assert_eq!(config.names(), ["port", "token", "allow", "refresh", "env"]);
        assert_eq!(
            config.key("refresh").and_then(|k| k.default.clone()),
            Some(Value::Duration(30_000))
        );
        assert_eq!(
            read.config_vocab,
            Some(ConfigVocab {
                settings: vec![
                    "port".into(),
                    "token".into(),
                    "allow".into(),
                    "refresh".into(),
                    "env".into()
                ],
                required: vec!["token".into()],
                repeatable: vec!["allow".into()],
                durations: vec!["refresh".into()],
            })
        );
        assert!(read.listing.is_empty());

        // A companion with no `[config]` takes an empty v1 block, and has no schema.
        let bare = super::read(HEADER, "@examples/web_ui", Shape::Companion).expect("reads");
        assert_eq!(bare.config_vocab, Some(ConfigVocab::default()));
        assert_eq!(bare.schema.config, None);
    }

    #[test]
    fn what_a_shape_may_declare_is_refused_otherwise() {
        assert_eq!(
            problem_as(
                &kind("card", "trigger", ""),
                "@acme/kanban",
                Shape::Companion
            ),
            "declares kinds, actions, withables or handle types, but its shape is `companion`; \
             only a `provider` provides them"
        );
        assert_eq!(
            problem_as(
                &handle("Card", &[("title", "string")]),
                "@examples/web_ui",
                Shape::Companion
            ),
            "declares kinds, actions, withables or handle types, but its shape is `companion`; \
             only a `provider` provides them"
        );
        assert_eq!(
            problem("[config]\n"),
            "declares a `[config]` table, but its shape is `provider`; only a `companion` \
             has a config file"
        );
    }

    #[test]
    fn a_value_table_of_any_shape_reads_clean_and_is_named_to_be_ignored() {
        // A plugin exposes no values, so a `[[value]]` is not read, whatever it holds:
        // install refuses a manifest that names one, and load warns it is ignored.
        let value = |body: &str| format!("[[value]]\n{body}\n");
        let cases = [
            (
                format!(
                    "{}{}",
                    action("move_to", ""),
                    value("name = \"me\"\ntype = \"string\"")
                ),
                Shape::Provider,
                vec!["me"],
            ),
            (
                value("name = \"me\"\ntype = \"enum\""),
                Shape::Provider,
                vec!["me"],
            ),
            (
                value("name = \"true\"\ntype = \"bool\""),
                Shape::Provider,
                vec!["true"],
            ),
            (
                value("name = \"me\"\ntype = \"string\"") + &value("name = \"自分 ✓\""),
                Shape::Provider,
                vec!["me", "自分 ✓"],
            ),
            // A conf-pack provides nothing a config reads, and still has the table named.
            (
                value("name = \"me\"\ntype = \"string\""),
                Shape::ConfPack,
                vec!["me"],
            ),
            (value("name = \"me\""), Shape::Companion, vec!["me"]),
        ];
        for (tables, shape, names) in cases {
            let read = read(&format!("{HEADER}{tables}"), "@acme/kanban", shape)
                .unwrap_or_else(|problem| panic!("{tables} reads: {problem}"));
            assert_eq!(read.ignored_values, names, "{tables}");
            assert!(
                !read.listing.iter().any(|row| row.starts_with("value")),
                "{tables}: {:?}",
                read.listing
            );
        }
        // A nameless one is still malformed, so nothing slips past install unnamed.
        assert_eq!(
            problem(&value("type = \"string\"")),
            "TOML parse error at line 7, column 1 7 | [[value]] missing field `name`"
        );
    }

    #[test]
    fn a_leaf_a_config_cannot_write_is_refused() {
        for (install, expected) in [
            (
                "@acme/kan-ban",
                "has the leaf `kan-ban`, which is not an identifier; a config names a proto 2 \
                 plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*",
            ),
            (
                "@local/9lives",
                "has the leaf `9lives`, which is not an identifier; a config names a proto 2 \
                 plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*",
            ),
            (
                "@acme/queue",
                "has the leaf `queue`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/len",
                "has the leaf `len`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/for",
                "has the leaf `for`, which is a reserved word; a config names a proto 2 \
                 plugin by its leaf, so it cannot be one",
            ),
            (
                "@acme/_",
                "has the leaf `_`, the discard name; a config names a proto 2 plugin by its \
                 leaf",
            ),
        ] {
            assert_eq!(
                problem_as("", install, Shape::Provider),
                expected,
                "{install}"
            );
        }
    }

    #[test]
    fn a_keyword_cannot_name_anything_a_config_would_spell() {
        let cases = [
            (
                kind("for", "trigger", ""),
                "declares kind `for`, which is a keyword; a keyword cannot name a plugin's kind",
            ),
            (
                action("return", ""),
                "declares action `return`, which is a keyword; a keyword cannot name a \
                 plugin's action",
            ),
            (
                "[[withable]]\nname = \"with\"\n".to_string(),
                "declares withable `with`, which is a keyword; a keyword cannot name a \
                 plugin's withable",
            ),
            (
                kind("card", "trigger", &setting("if", "type = \"bool\"")),
                "declares setting `if` on kind `card`, which is a keyword; a keyword cannot \
                 name a plugin's setting",
            ),
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"in\"\ntype = \"string\"\n",
                ),
                "declares reply field `in` on kind `fast`, which is a keyword; a keyword \
                 cannot name a plugin's reply field",
            ),
            (
                action(
                    "move_to",
                    &param("else", "type = \"string\"\nnamed_only = true"),
                ),
                "declares parameter `else` on action `move_to`, which is a keyword; a \
                 keyword cannot name a plugin's parameter",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_name_that_is_not_an_identifier_or_is_the_discard_is_refused() {
        assert_eq!(
            problem(&kind("card", "trigger", &setting("_", "type = \"string\""))),
            "declares setting `_` on kind `card`, the discard name; it cannot name a plugin's \
             setting"
        );
        assert_eq!(
            problem(&kind("pick-from", "trigger", "")),
            "declares kind `pick-from`, which is not an identifier ([A-Za-z_][A-Za-z0-9_]*)"
        );
        assert_eq!(
            problem(&action("move to", "")),
            "declares action `move to`, which is not an identifier ([A-Za-z_][A-Za-z0-9_]*)"
        );
    }

    #[test]
    fn a_parameter_cannot_use_any_reserved_word() {
        for word in ["len", "sandbox"] {
            assert_eq!(
                problem(&action(
                    "move_to",
                    &param(word, "type = \"string\"\nrequired = true")
                )),
                format!(
                    "declares parameter `{word}` on action `move_to`, which is a reserved \
                     word; a parameter cannot use one"
                )
            );
        }
    }

    #[test]
    fn a_setting_may_share_a_reserved_word_that_is_no_keyword() {
        // Settings get the keyword rule only: afkd's own schemas use `sandbox`/`env`/`queue`
        // keys, and a plugin's worker or companion may too. (A trigger kind may not, but for
        // §12.1's reason, pinned below.)
        let worker = kind(
            "fast",
            "worker",
            &["sandbox", "env", "queue"]
                .map(|name| setting(name, "type = \"string\""))
                .concat(),
        );
        let read = read(
            &format!("{HEADER}{worker}"),
            "@acme/kanban",
            Shape::Provider,
        )
        .expect("reserved-word settings on a worker read");
        assert_eq!(
            read.schema.workers["fast"].settings.names(),
            ["sandbox", "env", "queue"]
        );
        let config = "[config]\n[[config.setting]]\nname = \"env\"\ntype = \"string\"\n";
        assert!(super::read(&format!("{HEADER}{config}"), "@acme/web", Shape::Companion).is_ok());
    }

    #[test]
    fn a_trigger_kind_cannot_redeclare_a_service_key() {
        assert_eq!(
            problem(&trigger("card", &setting("work_dir", "type = \"string\""))),
            "declares `work_dir` on kind `card`, a key every service has (lang-v2 §12.1); a \
             trigger kind cannot redeclare it"
        );
        // `on_start` is the base service's slot, however it is passed (§12.1).
        assert_eq!(
            problem(&trigger(
                "card",
                &slot("on_start", "pre", &[("run", "afkd.Run")])
            )),
            "declares `on_start` on kind `card`, a key every service has (lang-v2 §12.1); a \
             trigger kind cannot redeclare it"
        );
    }

    #[test]
    fn at_most_one_kind_is_main() {
        let two =
            kind("card", "trigger", "main = true\n") + &kind("fast", "worker", "main = true\n");
        assert_eq!(
            problem(&two),
            "marks both kind `card` and kind `fast` main; a plugin has at most one main kind"
        );
    }

    #[test]
    fn kinds_actions_withables_and_handle_types_share_one_namespace() {
        let withable = |name: &str| format!("[[withable]]\nname = \"{name}\"\n");
        let cases = [
            (
                trigger("move_to", "") + &action("move_to", ""),
                "declares `move_to` as both a kind and an action; a plugin's kinds, actions, \
                 withables and handle types share one namespace",
            ),
            (
                action("lock", "") + &withable("lock"),
                "declares `lock` as both an action and a withable; a plugin's kinds, actions, \
                 withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &trigger("Card", ""),
                "declares `Card` as both a handle type and a kind; a plugin's kinds, actions, \
                 withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &action("Card", ""),
                "declares `Card` as both a handle type and an action; a plugin's kinds, \
                 actions, withables and handle types share one namespace",
            ),
            (
                handle("Card", &[]) + &handle("Card", &[("title", "string")]),
                "declares handle type `Card` twice",
            ),
            (
                trigger("card", "") + &kind("card", "worker", ""),
                "declares kind `card` twice",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_kind_is_held_to_its_role() {
        let cases = [
            (
                kind("card", "tracker", ""),
                "declares kind `card` with role `tracker`; a kind's role is `trigger` or \
                 `worker`",
            ),
            (
                kind("fast", "worker", "claims = true\n"),
                "declares worker kind `fast` with `claims`; only a trigger kind claims work",
            ),
            (
                kind(
                    "fast",
                    "worker",
                    &slot("on_run", "", &[("run", "afkd.Run")]),
                ),
                "declares a slot on worker kind `fast`; only a trigger kind has slots",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    "[[kind.reply]]\nname = \"tokens\"\ntype = \"int\"\n",
                ),
                "declares a reply field on trigger kind `card`; only a worker kind replies",
            ),
            (
                kind(
                    "fast",
                    "worker",
                    "[[kind.reply]]\nname = \"text\"\ntype = \"string\"\n",
                ),
                "declares reply field `text` on kind `fast`, which every reply has; a worker \
                 kind declares only the fields beyond ok, text, duration, error",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn slots_start_on_and_run_pre_or_post_the_run_or_are_on_run() {
        let run = [("run", "afkd.Run")];
        assert_eq!(
            problem(&trigger("card", &slot("claimed", "pre", &run))),
            "declares slot `claimed` on kind `card`, which does not start `on_`; every slot \
             does"
        );
        assert_eq!(
            problem(&trigger("card", &slot("on_claim", "during", &run))),
            "declares slot `on_claim` on kind `card` with `when = \"during\"`; a slot other \
             than `on_run` runs `\"pre\"` or `\"post\"` the run"
        );
        assert_eq!(
            problem(&trigger("card", &slot("on_claim", "", &run))),
            "declares slot `on_claim` on kind `card` with no `when`; a slot other than \
             `on_run` runs `\"pre\"` or `\"post\"` the run"
        );
        assert_eq!(
            problem(&kind("card", "trigger", &slot("on_run", "pre", &run))),
            "declares slot `on_run` on kind `card` with a `when`; `on_run` is the run itself"
        );
        assert_eq!(
            problem(&trigger("card", &setting("on_claim", "type = \"string\""))),
            "declares setting `on_claim` on kind `card`, which starts `on_`; a name starting \
             `on_` is a slot, declared as `[[kind.slot]]`"
        );
        let run_post = [("run", "afkd.Run"), ("outcome", "afkd.Outcome")];
        let twice = trigger(
            "card",
            &(setting("board", "type = \"string\"")
                + &slot("on_done", "post", &run_post)
                + &slot("on_done", "post", &run_post)),
        );
        assert_eq!(problem(&twice), "declares `on_done` on kind `card` twice");
        let twice = trigger("card", &slot("on_run", "", &run));
        assert_eq!(problem(&twice), "declares `on_run` on kind `card` twice");
        let twice = trigger(
            "card",
            &(setting("board", "type = \"string\"") + &setting("board", "type = \"int\"")),
        );
        assert_eq!(problem(&twice), "declares `board` on kind `card` twice");
    }

    #[test]
    fn a_float_is_a_scalar_whose_default_is_a_toml_float() {
        let tables = format!(
            "{}{}",
            handle("Card", &[("score", "float"), ("weights", "map[float]")]),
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
            Shape::Provider,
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
                    &[
                        ("title", "string"),
                        ("labels", "list[string]"),
                        ("votes", "int")
                    ]
                )
            ),
            "@acme/kanban",
            Shape::Provider,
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

        let cases = [
            (
                handle("Card", &[("id", "int")]),
                "declares field `id` on handle `Card`, which every handle has; a handle type \
                 declares only the fields beyond id and key",
            ),
            (
                handle("Card", &[("key", "string")]),
                "declares field `key` on handle `Card`, which every handle has; a handle type \
                 declares only the fields beyond id and key",
            ),
            (
                handle("Card", &[("title", "string"), ("title", "int")]),
                "declares field `title` on handle `Card` twice",
            ),
            (
                handle("Card", &[("in", "string")]),
                "declares field `in` on handle `Card`, which is a keyword; a keyword cannot \
                 name a plugin's field",
            ),
            (
                handle("Card", &[("list", "enum")]),
                "declares field `list` on handle `Card` with type `enum`; a type is int, float, \
                 bool, string, duration, list[T] or map[T]",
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
                "declares handle type `card`, which is not Ada_Case; name it `Card`",
            ),
            (
                handle("pull_request", &[]),
                "declares handle type `pull_request`, which is not Ada_Case; name it \
                 `Pull_Request`",
            ),
            (
                handle("PullRequest", &[]),
                "declares handle type `PullRequest`, which is not Ada_Case; name it \
                 `Pull_Request`",
            ),
            (
                handle("MR", &[]),
                "declares handle type `MR`, which is not Ada_Case; name it `Mr`",
            ),
            (
                handle("_1", &[]),
                "declares handle type `_1`, which is not Ada_Case; start it with a letter",
            ),
            (
                handle("Error", &[("board", "string")]),
                "declares handle type `Error`, which afkd provides for every plugin as its \
                 actions' error type; name the handle type otherwise",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
    }

    #[test]
    fn a_handle_type_named_as_a_worker_kinds_agent_or_reply_type_is_refused() {
        let main_worker = kind("echoer", "worker", "main = true\n");
        let deep = kind("deep_think", "worker", "");
        let cases = [
            (
                handle("Reply", &[("body", "string")]) + &main_worker,
                "declares handle type `Reply`, which afkd provides for worker kind `echoer` \
                 as its reply type; name the handle type otherwise",
            ),
            (
                handle("Agent", &[]) + &main_worker,
                "declares handle type `Agent`, which afkd provides for worker kind `echoer` \
                 as its agent type; name the handle type otherwise",
            ),
            (
                handle("Deep_Think_Agent", &[]) + &main_worker + &deep,
                "declares handle type `Deep_Think_Agent`, which afkd provides for worker \
                 kind `deep_think` as its agent type; name the handle type otherwise",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&tables), expected, "{tables}");
        }
        // A worker kind that is not main gives no bare `Reply`, and a plugin with no worker
        // kind gives none at all.
        for tables in [
            handle("Reply", &[]) + &deep,
            handle("Reply", &[]) + &handle("Agent", &[]),
        ] {
            let read = read(
                &format!("{HEADER}{tables}"),
                "@acme/kanban",
                Shape::Provider,
            );
            assert!(read.is_ok(), "{tables}: {read:?}");
        }
    }

    #[test]
    fn a_slot_or_action_naming_an_undeclared_handle_type_is_refused() {
        let card =
            handle("Card", &[("title", "string")]) + &handle("Pull_Request", &[("number", "int")]);
        let claiming = |body: &str| {
            kind(
                "card",
                "trigger",
                &format!(
                    "claims = true\n{}{body}",
                    slot("on_run", "", &[("run", "afkd.Run"), ("card", "Card")])
                ),
            )
        };
        let cases = [
            (
                claiming(&slot("on_claim", "pre", &[("card", "Crad")])),
                "declares parameter `card` on slot `on_claim` on kind `card` with type `Crad`; \
                 a slot parameter is afkd.Run, afkd.Outcome or a handle type it declares \
                 (Card, Pull_Request)",
            ),
            (
                claiming(&slot(
                    "on_claim",
                    "pre",
                    &[("run", "Run"), ("card", "Card")],
                )),
                "declares parameter `run` on slot `on_claim` on kind `card` with type `Run`; a \
                 slot parameter is afkd.Run, afkd.Outcome or a handle type it declares (Card, \
                 Pull_Request)",
            ),
            (
                action(
                    "move_to",
                    &param("card", "type = \"kanban.Card\"\nrequired = true"),
                ),
                "declares parameter `card` on action `move_to` with type `kanban.Card`; a type \
                 is int, float, bool, string, duration, enum, list[T], map[T] or a handle type \
                 it declares (Card, Pull_Request)",
            ),
            (
                "[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"card\"\n\
                 type = \"Issue\"\nrequired = true\n"
                    .to_string(),
                "declares parameter `card` on withable `lock` with type `Issue`; a type is \
                 int, float, bool, string, duration, enum, list[T], map[T] or a handle type \
                 it declares (Card, Pull_Request)",
            ),
        ];
        for (tables, expected) in cases {
            assert_eq!(problem(&format!("{card}{tables}")), expected, "{tables}");
        }
        // With no handle type declared, the slot names none and a param's types are the
        // value types.
        assert_eq!(
            problem(&kind(
                "card",
                "trigger",
                &slot("on_run", "", &[("run", "afkd.Run"), ("card", "Card")])
            )),
            "declares parameter `card` on slot `on_run` on kind `card` with type `Card`; a slot \
             parameter is afkd.Run, afkd.Outcome, or a handle type it declares, and it \
             declares none"
        );
        assert_eq!(
            problem(&action(
                "move_to",
                &param("card", "type = \"Card\"\nrequired = true")
            )),
            "declares parameter `card` on action `move_to` with type `Card`; a type is int, \
             float, bool, string, duration, enum, list[T] or map[T]"
        );
    }

    #[test]
    fn slots_are_passed_the_run_once_it_exists_the_item_and_after_the_run_the_outcome() {
        let handles =
            handle("Card", &[("title", "string")]) + &handle("Pull_Request", &[("number", "int")]);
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
                 core.Run); afkd passes a slot run before the run of a claiming kind (its \
                 item's handle), and no run: none exists yet",
            ),
            (
                claiming(&slot("on_claim", "pre", &[run, card, outcome])),
                "declares slot `on_claim` on kind `card` taking (run: core.Run, card: \
                 kanban.Card, outcome: core.Outcome); afkd passes a slot run before the run of \
                 a claiming kind (its item's handle), and no run: none exists yet",
            ),
            (
                claiming(&slot("on_claim", "pre", &[])),
                "declares slot `on_claim` on kind `card` taking no parameters; afkd passes a \
                 slot run before the run of a claiming kind (its item's handle), and no run: \
                 none exists yet",
            ),
            (
                unclaiming(&slot("on_check", "pre", &[card])),
                "declares slot `on_check` on kind `check` taking (card: kanban.Card); afkd \
                 passes no parameters to a slot run before the run of a kind that claims \
                 nothing: no run exists yet",
            ),
            (
                claiming(&slot("on_done", "post", &[run, card])),
                "declares slot `on_done` on kind `card` taking (run: core.Run, card: \
                 kanban.Card); afkd passes a slot run after the run of a claiming kind \
                 (core.Run, its item's handle, core.Outcome)",
            ),
            (
                kind("check", "trigger", &slot("on_run", "", &[run, card])),
                "declares slot `on_run` on kind `check` taking (run: core.Run, card: \
                 kanban.Card); afkd passes `on_run` of a kind that claims nothing (core.Run)",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    &format!("claims = true\n{}", slot("on_run", "", &[run])),
                ),
                "declares slot `on_run` on kind `card` taking (run: core.Run); afkd passes \
                 `on_run` of a claiming kind (core.Run, its item's handle)",
            ),
            (
                kind(
                    "card",
                    "trigger",
                    &format!("claims = true\n{}", slot("on_run", "", &[])),
                ),
                "declares slot `on_run` on kind `card` taking no parameters; afkd passes \
                 `on_run` of a claiming kind (core.Run, its item's handle)",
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
    fn an_installed_pre_slot_that_still_takes_the_run_reads_as_the_item() {
        // The tracker releases installed today declare `on_claim` as `(afkd.Run, item)`:
        // the leading run is dropped silently, until new releases ship.
        let old = kanban_fixture("@acme/kanban").replace(
            "  param = [ { name = \"card\", type = \"Card\" } ]\n",
            "  param = [ { name = \"run\", type = \"afkd.Run\" }, { name = \"card\", type = \
             \"Card\" } ]\n",
        );
        assert_ne!(
            old,
            kanban_fixture("@acme/kanban"),
            "the fixture has the new shape"
        );
        let read = read(&old, "@acme/kanban", Shape::Provider)
            .unwrap_or_else(|problem| panic!("the installed shape reads: {problem}"));
        assert_eq!(read.schema, kanban().schema);
        let on_claim = &read.schema.triggers["card"]
            .settings
            .key("on_claim")
            .unwrap()
            .ty;
        let ValueType::Slot(sig) = on_claim else {
            panic!("on_claim is a slot: {on_claim:?}");
        };
        assert_eq!(sig.head("on_claim"), "on_claim(card: kanban.Card)");
        // A kind that claims nothing reads its old `(afkd.Run)` as passed nothing.
        let tables = kind(
            "check",
            "trigger",
            &(slot("on_run", "", &[("run", "afkd.Run")])
                + &slot("on_check", "pre", &[("run", "afkd.Run")])),
        );
        assert_eq!(
            pre_slot(&tables, "check", "on_check"),
            SlotSig::new(Timing::PreRun, Vec::new())
        );
    }

    #[test]
    fn a_handle_parameter_is_the_required_first_positional() {
        let card = handle("Card", &[("title", "string")]);
        let first = param("card", "type = \"Card\"\nrequired = true");
        let cases = [
            (
                param("list", "type = \"string\"\nrequired = true") + &first,
                "declares handle parameter `card` on action `move_to` after parameter `list`; \
                 a handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                first.clone() + &param("other", "type = \"Card\"\nrequired = true"),
                "declares handle parameter `other` on action `move_to` after parameter `card`; \
                 a handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                param("card", "type = \"Card\"\nnamed_only = true"),
                "declares handle parameter `card` on action `move_to` with `named_only`; a \
                 handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                param("card", "type = \"Card\"\ndefault = \"42\""),
                "declares handle parameter `card` on action `move_to` with a `default`; a \
                 handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
            (
                param("card", "type = \"Card\""),
                "declares handle parameter `card` on action `move_to` without `required`; a \
                 handle parameter is the action's first, positional and required, with no \
                 `default`: the item it acts on",
            ),
        ];
        for (params, expected) in cases {
            assert_eq!(
                problem(&format!("{card}{}", action("move_to", &params))),
                expected,
                "{params}"
            );
        }
        // The same rule holds a withable's.
        assert_eq!(
            problem(&format!(
                "{card}[[withable]]\nname = \"lock\"\n[[withable.param]]\nname = \"ttl\"\n\
                 type = \"duration\"\nrequired = true\n[[withable.param]]\nname = \"card\"\n\
                 type = \"Card\"\nrequired = true\n"
            )),
            "declares handle parameter `card` on withable `lock` after parameter `ttl`; a \
             handle parameter is the withable's first, positional and required, with no \
             `default`: the item it acts on"
        );
    }

    #[test]
    fn a_setting_is_typed_and_its_default_fits() {
        let on_card = |rest: &str| problem(&kind("card", "trigger", &setting("pick_from", rest)));
        let cases = [
            (
                "type = \"text\"",
                "declares setting `pick_from` on kind `card` with type `text`; a type is int, \
                 float, bool, string, duration, enum, list[T] or map[T]",
            ),
            (
                "type = \"map[enum]\"\nvalues = [\"a\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `map[enum]` is not an enum",
            ),
            (
                "type = \"list[list[int]]\"",
                "declares setting `pick_from` on kind `card` with type `list[list[int]]`; a \
                 type is int, float, bool, string, duration, enum, list[T] or map[T]",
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
                "type = \"enum\"\nvalues = [\"top\", \"top\"]",
                "declares setting `pick_from` on kind `card` with enum word `top` listed twice",
            ),
            (
                "type = \"string\"\nvalues = [\"top\"]",
                "declares setting `pick_from` on kind `card` with `values`, but its type \
                 `string` is not an enum",
            ),
            (
                "type = \"string\"\njitter = true",
                "declares setting `pick_from` on kind `card` with `jitter`, but its type is \
                 not `duration`",
            ),
            (
                "type = \"string\"\nrequired = true\ndefault = \"Backlog\"",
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
                "type = \"enum\"\nvalues = [\"top\"]\ndefault = \"bottom\"",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `enum`",
            ),
            (
                "type = \"list[int]\"\ndefault = [1, \"2\"]",
                "declares setting `pick_from` on kind `card` with a `default` that is not of \
                 type `list[int]`",
            ),
            (
                "type = \"string\"\nnamed_only = true",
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
                param("at", "type = \"string\"\nnamed_only = true")
                    + &param("list", "type = \"string\"\nrequired = true"),
                "declares positional parameter `list` on action `move_to` after named-only \
                 parameter `at`; named-only parameters come last",
            ),
            (
                param("at", "type = \"string\"\ndefault = \"top\"")
                    + &param("list", "type = \"string\"\nrequired = true"),
                "declares required parameter `list` on action `move_to` after defaulted \
                 parameter `at`; required positionals come first",
            ),
            (
                param("list", "type = \"string\""),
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
                param("list", "type = \"string\"\nrequired = true")
                    + &param("list", "type = \"int\"\nrequired = true"),
                "declares parameter `list` on action `move_to` twice",
            ),
        ];
        for (params, expected) in cases {
            assert_eq!(problem(&action("move_to", &params)), expected, "{params}");
        }
    }
}
