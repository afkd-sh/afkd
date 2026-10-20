//! Settings schemas (lang-v2 §4.3, §9.1, §10.1, §11.1, §12.1, §13, §16.3, §16.4, §17):
//! what each settings body may hold, and the §18.2 "Settings" checks every body shares.
//!
//! A [`Schema`] lists a body's [`Key`]s: each has a [`ValueType`], and may be required,
//! take a jitter range, carry a default, or be a code slot. The compiled-in schemas are
//! the functions of this module, one per definition and trigger kind, transcribing the
//! spec's tables; a plugin's come from its proto 2 manifest through [`Schemas`], which
//! the app fills from the installed manifests and the tests fill with a double.
//!
//! `check_body` holds every rule that does not depend on where a body lives, so a
//! rule has one wording in a definition, the `daemon` block, `top.afkd` and a plugin
//! config file alike: unknown and duplicate keys, missing required keys, a value's
//! shape and type, enum words, list vs single value, jitter, int ranges, paths, env
//! var names, and a code slot's parentheses. What needs the rest of the program (lanes,
//! the sandbox a service names, identities, the call graph, a slot's parameters) is the
//! checker's.
//! [`check_top`] checks `top.afkd` (§17.2) with it, and [`top_settings`] reads a
//! checked `top.afkd` back as the client's settings.
//!
//! Decisions the spec leaves to the schema check:
//! - **Enum words are syntactic.** Where a key or list item takes enum words, the value
//!   is a bare name spelled as one of them; a name that also resolves (a constant
//!   `high`) still counts as the word. A quoted `"high"`, or any other expression, is an
//!   error. A bare word where the key takes none, and which names nothing, is an unknown
//!   name, with the hint to quote it where a string fits.
//! - **A list key takes a lone value** (§4.3): an item of its type is a list of one, judged
//!   as an item, and a value that already is a list is that list. A list of bare words
//!   takes only words, so there a lone value is always an item.
//! - **String formats are not checked here**: `"HH:MM"`, `":MM"`, `between`'s two
//!   items, IANA zones and `host:port` are typed only; lowering parses them.
//! - **Absolute paths.** A known string not starting with `/` is an error, `"."`
//!   included. fswatch `paths` may be relative, but not start with `~` (§13.5).
//! - **Slot signatures (§12.6).** The base service owns `on_start()` and `on_stop()`,
//!   which take nothing; the trigger kind owns its run slots and their parameters, a
//!   compiled-in kind's `on_run` from [`trigger`] and a plugin's from its manifest.
//!   [`service`] puts the two together.
//! - **Values not known at load** (`??` over a constant) skip every
//!   value check rather than guess.
//! - **An enum default** is held as a [`Value::Str`] of its word.
//! - **A user schema's body** (§5.11) is checked by the same rules: its value fields are
//!   [`ValueType::Typed`] by their written type, a user enum's are its words, and its
//!   slots are [`Timing::Called`], with the return types [`SlotSig::rets`] names.
//! - **A password** ([`ValueType::Password`]) is never empty, and is `nil` only where
//!   `nil` is written as the whole value: a `nil` anywhere else in it, or one an unset
//!   variable or a constant gives at load, is an error, so no environment opens the
//!   daemon's endpoint (§17.1). The error names the variable when the value reads it
//!   itself.

use std::collections::{BTreeMap, HashMap};

use crate::ast::{self, Block, Body, Expr, ExprKind, Member, Setting, SettingValue, StrPart};
use crate::check::{env_field, is_nil, mismatch_hint, strip_parens, NEVER_NIL_HINT};
use crate::consts::{Entries, Value};
use crate::diag::{Diagnostic, Severity, Span};
use crate::float::Float;
use crate::ir;
use crate::package::SettingsFile;
use crate::stdlib;
use crate::suggest::{boolean_spelling, nearest, null_word, snippet, NO_NULL};
use crate::types::{with_article, Type};

/// The most instances a service runs (§12.1, §12.5).
pub const MAX_INSTANCES: i64 = 10;
/// The widest `icon`, in display cells (§12.1).
pub const MAX_ICON_WIDTH: usize = 8;
/// The longest `description`, in characters (§12.1).
pub const MAX_DESCRIPTION_LEN: usize = 200;
/// A webhook `secret` shorter than this warns (§13.6, v1's `is_weak_id`, ADR-0055).
pub const MIN_SECRET_LEN: usize = 32;
/// A lane's largest capacity (§11.1).
pub const MAX_CAPACITY: i64 = 32;

/// The keys one settings body may hold.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schema {
    /// In the order the spec lists them.
    pub keys: Vec<Key>,
}

impl Schema {
    /// A schema of `keys`.
    pub fn new(keys: Vec<Key>) -> Self {
        Self { keys }
    }

    /// Key `name`, if the schema has it.
    pub fn key(&self, name: &str) -> Option<&Key> {
        self.keys.iter().find(|key| key.name == name)
    }

    /// Every key's name, in order.
    pub fn names(&self) -> Vec<&str> {
        self.keys.iter().map(|key| key.name.as_str()).collect()
    }

    /// This schema's keys, then those of `other` it does not have: a key of the same
    /// name is this schema's.
    pub fn with(mut self, other: &Schema) -> Self {
        for key in &other.keys {
            if self.key(&key.name).is_none() {
                self.keys.push(key.clone());
            }
        }
        self
    }
}

/// One key of a [`Schema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The key's spelling.
    pub name: String,
    /// What its value is; a code slot is [`ValueType::Slot`].
    pub ty: ValueType,
    /// A body must set it.
    pub required: bool,
    /// It takes a jitter range `lo~hi` as well as one duration (§2.6).
    pub jitter: bool,
    /// What it is when not set, if anything.
    pub default: Option<Value>,
}

impl Key {
    /// An optional key of type `ty`, with no default or jitter.
    pub fn new(name: &str, ty: ValueType) -> Self {
        Self {
            name: name.into(),
            ty,
            required: false,
            jitter: false,
            default: None,
        }
    }

    /// The key, required.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// The key, taking a jitter range.
    pub fn jitter(mut self) -> Self {
        self.jitter = true;
        self
    }

    /// The key, defaulting to `value`.
    pub fn default(mut self, value: Value) -> Self {
        self.default = Some(value);
        self
    }
}

/// What a key's value is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueType {
    /// An `int` from `min` to `max`, both included.
    Int {
        /// The least value.
        min: i64,
        /// The greatest value.
        max: i64,
    },
    /// A `float`.
    Float,
    /// A `bool`.
    Bool,
    /// A `string`, with what a path must look like.
    Str(StrRule),
    /// A `duration`.
    Duration,
    /// One of these bare words (§5.2).
    Enum(Vec<String>),
    /// A value of the type, or one of these bare words: `instances auto`, a monthly day
    /// token.
    Or(Box<ValueType>, Vec<String>),
    /// A `list` of the type: a list literal, a bare comma list, a lone item, or a value
    /// that already is a list (§4.3).
    List(Box<ValueType>),
    /// A `map` of the type, keyed as the rule says.
    Map(Box<ValueType>, MapKeys),
    /// `nil`, a value that may be `nil`, or a value the first type takes: a user
    /// schema's `list[T]?`, `map[T]?` or enum `E?` field (§5.11), of the declared type.
    Optional(Box<ValueType>, Type),
    /// A sandbox's name.
    Sandbox,
    /// A queue's name.
    Queue,
    /// Nested settings bodies whose leaves are of the type: `top.afkd`'s `keys`.
    Tree(Box<ValueType>),
    /// A code slot: `(params) { statements }`, with its parameters and when it runs.
    Slot(SlotSig),
    /// A value of a user schema's field (§5.11), of its written type: a constant, a
    /// literal, `env.get(…)`, an instance by name, a struct literal, `nil` for a `T?`.
    Typed(Type),
    /// A non-empty `string`; `open` when a literally written `nil` binds unauthenticated
    /// (the daemon's, §17.1), else left out to have none (`top.afkd`'s, §17.2).
    Password {
        /// Whether `nil` is a value.
        open: bool,
    },
    /// A user schema's field whose written type did not read (§18.1), which is already
    /// reported: it takes whatever it is set to, walked for its own consistency only,
    /// and is never missing.
    Unread,
}

impl ValueType {
    /// A string that may be any text.
    pub fn string() -> Self {
        ValueType::Str(StrRule::Any)
    }

    /// Bare words `words`.
    pub fn words(words: &[&str]) -> Self {
        ValueType::Enum(words.iter().map(|w| w.to_string()).collect())
    }

    /// A list of `item`.
    pub fn list(item: ValueType) -> Self {
        ValueType::List(Box::new(item))
    }

    /// The checked type a value of this key has, for typing it; `None` for what only
    /// bare words or a body make.
    pub fn ty(&self) -> Option<Type> {
        Some(match self {
            ValueType::Int { .. } => Type::Int,
            ValueType::Float => Type::Float,
            ValueType::Bool => Type::Bool,
            ValueType::Str(_) => Type::String,
            ValueType::Duration => Type::Duration,
            ValueType::Or(base, _) => return base.ty(),
            ValueType::List(item) => Type::List(Box::new(item.ty().unwrap_or(Type::Unknown))),
            ValueType::Map(item, _) => Type::Map(Box::new(item.ty().unwrap_or(Type::Unknown))),
            ValueType::Optional(_, ty) => ty.clone(),
            ValueType::Sandbox => Type::Sandbox,
            ValueType::Queue => Type::Queue,
            ValueType::Typed(ty) => ty.clone(),
            ValueType::Unread => Type::Unknown,
            // What a password is written as; the daemon's `nil` is checked apart.
            ValueType::Password { .. } => Type::String,
            ValueType::Enum(_) | ValueType::Tree(_) | ValueType::Slot(_) => return None,
        })
    }
}

/// What a string key's text must look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrRule {
    /// Anything.
    Any,
    /// An absolute path (§10.1, §12.1, §17.1).
    Absolute,
    /// A path that may be relative, but does not start with `~` (§13.5).
    Relative,
}

/// What a map key's keys must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapKeys {
    /// Any string.
    Any,
    /// Environment variable names, `[A-Za-z_][A-Za-z0-9_]*` (§12.1).
    EnvNames,
}

/// When a code slot runs (§12.3, §12.6, §13.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// The base service's `on_start` and `on_stop`, which are not part of any run.
    Base,
    /// The trigger kind's `on_run`.
    Run,
    /// A trigger hook run before the run, such as `on_claim`: passed the item and no
    /// run, since none exists yet.
    PreRun,
    /// A trigger hook run after it, such as `on_done`, which also gets the outcome.
    PostRun,
    /// A user schema's slot (§5.11), run when code calls it.
    Called,
}

/// A code slot's signature (§12.6): when it runs, the parameters its kind passes, and
/// what it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotSig {
    /// When it runs.
    pub timing: Timing,
    /// What it is passed, in order; a slot names every one.
    pub params: Vec<SlotParam>,
    /// What it returns: only a user schema's slot returns anything (§5.11).
    pub rets: Vec<Type>,
}

impl SlotSig {
    /// A slot run at `timing`, passed `params`, returning nothing.
    pub fn new(timing: Timing, params: Vec<SlotParam>) -> Self {
        Self {
            timing,
            params,
            rets: Vec::new(),
        }
    }

    /// The slot, returning `rets`.
    pub fn returning(mut self, rets: Vec<Type>) -> Self {
        self.rets = rets;
        self
    }

    /// `key(a: T, b: U)`, the slot's whole signature, as a hint writes it.
    pub fn head(&self, key: &str) -> String {
        let params: Vec<String> = self.params.iter().map(SlotParam::shown).collect();
        format!("{key}({})", params.join(", "))
    }

    /// `(a: T, b: U)`, or `none` for a slot passed nothing.
    pub fn shown(&self) -> String {
        if self.params.is_empty() {
            return "none".into();
        }
        let params: Vec<String> = self.params.iter().map(SlotParam::shown).collect();
        format!("({})", params.join(", "))
    }
}

/// One parameter a slot is passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotParam {
    /// Its name, as a hint writes it.
    pub name: String,
    /// Its type.
    pub ty: Type,
}

impl SlotParam {
    /// A parameter `name` of type `ty`.
    pub fn new(name: &str, ty: Type) -> Self {
        Self {
            name: name.into(),
            ty,
        }
    }

    /// `name: T`, as a slot writes it.
    pub fn shown(&self) -> String {
        format!("{}: {}", self.name, self.ty)
    }
}

/// The parameters of a run slot (§12.6): the run, then the claimed item when the kind
/// claims one.
pub fn run_params(item: Option<Type>) -> Vec<SlotParam> {
    let mut params = vec![SlotParam::new("run", Type::Run)];
    params.extend(item.map(|ty| SlotParam::new("item", ty)));
    params
}

/// The parameters of a trigger hook run at `timing` (§13.8): only the item before the
/// run, which does not exist yet; a run slot's otherwise, and the outcome after the run.
pub fn hook_params(timing: Timing, item: Option<Type>) -> Vec<SlotParam> {
    if timing == Timing::PreRun {
        return item
            .map(|ty| SlotParam::new("item", ty))
            .into_iter()
            .collect();
    }
    let mut params = run_params(item);
    if timing == Timing::PostRun {
        params.push(SlotParam::new("outcome", Type::Outcome));
    }
    params
}

/// A trigger or worker kind: its settings, its `on_run`'s parameters, and whether it
/// claims work (§12.6, §13.8).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KindSchema {
    /// The kind's own keys: a manifest's, or the spec's table. A trigger hook is a key
    /// of type [`ValueType::Slot`].
    pub settings: Schema,
    /// What a trigger's `on_run` is passed; empty for a worker.
    pub on_run: Vec<SlotParam>,
    /// A trigger that takes one card, issue or merge request per run, so afkd's claim
    /// keys and `session per_claim` apply.
    pub claims: bool,
    /// A worker's reply fields beyond the core ones, by name: a manifest's.
    pub reply: BTreeMap<String, ValueType>,
}

/// What a plugin's manifest declares (§16.3, §16.4).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginSchema {
    /// The kind written as the bare leaf, if the plugin marks one.
    pub main: Option<String>,
    /// Its trigger kinds, by name, the main one included.
    pub triggers: BTreeMap<String, KindSchema>,
    /// Its worker kinds, by name, the main one included.
    pub workers: BTreeMap<String, KindSchema>,
    /// A companion's or provider's config file schema, if it declares one.
    pub config: Option<Schema>,
    /// Its actions, by name: each returns the plugin's `<leaf>.Error?`, and one that acts on an item
    /// takes its handle first (§16.3).
    pub actions: BTreeMap<String, CallSchema>,
    /// What it offers to `with`, by name: each returns a `core.Scope` (§15.2).
    pub withables: BTreeMap<String, CallSchema>,
    /// Its handle types, by name (§5.9).
    pub handles: BTreeMap<String, HandleSchema>,
}

/// The fields every handle has, whatever its plugin declares: the plugin's own `id` for the
/// item, and afkd's claim `key` for it. Both are strings.
pub const HANDLE_CORE: [&str; 2] = ["id", "key"];

/// A plugin's handle type (§5.9): an opaque item its code reads the fields of.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HandleSchema {
    /// Its read-only fields beyond [`HANDLE_CORE`], by name.
    pub fields: BTreeMap<String, ValueType>,
}

/// The parameters of a plugin's action or withable (§8.1, §16.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallSchema {
    /// In declaration order: the positional ones, then the named-only ones.
    pub params: Vec<ParamSchema>,
}

/// One parameter of a [`CallSchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamSchema {
    /// Its name.
    pub name: String,
    /// What its argument is.
    pub ty: ParamType,
    /// Passed by name only: §8.1's `~`.
    pub named_only: bool,
    /// A call must pass it.
    pub required: bool,
    /// What it is when not passed, if anything.
    pub default: Option<Value>,
}

/// What a plugin action's or withable's parameter takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamType {
    /// A value of the type.
    Value(ValueType),
    /// A handle of the plugin's: always a [`Type::Handle`].
    Handle(Type),
}

/// Where the schemas of installed plugins come from: their proto 2 manifests. The app
/// fills this; the tests fill it with a double.
pub trait Schemas {
    /// The schema of installed plugin `install` (`@scope/name`), if its manifest has one.
    fn plugin(&self, install: &str) -> Option<&PluginSchema>;

    /// Whether skill `name` is bundled or provided by an installed plugin (§9.6).
    fn has_skill(&self, name: &str) -> bool;

    /// The IANA zone names a `timezone` setting may name (§13.2), from the host's zone
    /// database; `None` where the host has none — a browser — and then no zone is judged.
    fn time_zones(&self) -> Option<&[String]> {
        None
    }
}

// --- The compiled-in schemas ----------------------------------------------------------

fn str_value(text: &str) -> Value {
    Value::Str(text.into())
}

fn ms(ms: i64) -> Value {
    Value::Duration(ms)
}

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;

/// The weekday enum words (§13.2).
const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// `queue { … }` (§11.1).
pub fn queue() -> Schema {
    Schema::new(vec![Key::new(
        "capacity",
        ValueType::Int {
            min: 0,
            max: MAX_CAPACITY,
        },
    )
    .default(Value::Int(1))])
}

/// `sandbox { … }` (§10.1).
pub fn sandbox() -> Schema {
    let paths = || ValueType::list(ValueType::Str(StrRule::Absolute));
    Schema::new(vec![
        Key::new("network", ValueType::words(&["none", "loopback", "host"]))
            .default(str_value("none")),
        Key::new("read_only", paths()).default(Value::List(Vec::new())),
        Key::new("read_write", paths()).default(Value::List(Vec::new())),
    ])
}

/// The keys every worker kind has, compiled in or a plugin's (§9.1).
pub fn worker_common() -> Schema {
    Schema::new(vec![
        Key::new("timeout", ValueType::Duration).default(ms(HOUR)),
        Key::new("skills", ValueType::list(ValueType::string())).default(Value::List(Vec::new())),
        Key::new(
            "session",
            ValueType::words(&["none", "per_claim", "shared"]),
        )
        .default(str_value("none")),
    ])
}

/// The compiled-in agent kinds (§9.2).
pub const AGENT_KINDS: [&str; 2] = ["claude", "codex"];

/// `agent(kind) { … }` for compiled-in `kind` (§9.1), afkd's common keys included.
pub fn agent(kind: &str) -> Option<Schema> {
    let strings = || ValueType::list(ValueType::string());
    let own = match kind {
        "claude" => vec![
            Key::new("model", ValueType::string()),
            Key::new(
                "effort",
                ValueType::words(&["low", "medium", "high", "xhigh", "max"]),
            ),
            Key::new(
                "permission_mode",
                ValueType::words(&[
                    "accept_edits",
                    "auto",
                    "bypass_permissions",
                    "dont_ask",
                    "manual",
                    "plan",
                ]),
            ),
            Key::new("tools", strings()),
            Key::new("allow", strings()),
            Key::new("deny", strings()),
        ],
        "codex" => vec![
            Key::new("model", ValueType::string()),
            Key::new(
                "effort",
                ValueType::words(&["minimal", "low", "medium", "high", "xhigh"]),
            ),
        ],
        _ => return None,
    };
    Some(worker_common().with(&Schema::new(own)))
}

/// The keys every service has, whatever its trigger kind (§12.1): `on_run` passed
/// nothing, as [`service`] fills it from the kind.
pub fn service_reserved() -> Schema {
    let slot = |timing| ValueType::Slot(SlotSig::new(timing, Vec::new()));
    Schema::new(vec![
        Key::new("on_run", slot(Timing::Run)).required(),
        Key::new("on_start", slot(Timing::Base)),
        Key::new("on_stop", slot(Timing::Base)),
        Key::new("work_dir", ValueType::Str(StrRule::Absolute)),
        Key::new("sandbox", ValueType::Sandbox),
        Key::new("queue", ValueType::Queue),
        Key::new("priority", ValueType::words(&["low", "normal", "high"]))
            .default(str_value("normal")),
        Key::new(
            "env",
            ValueType::Map(Box::new(ValueType::string()), MapKeys::EnvNames),
        )
        .default(Value::Map(Entries::new())),
        Key::new("autostart", ValueType::Bool).default(Value::Bool(true)),
        Key::new("keep_runs", ValueType::words(&["always", "on_fail"]))
            .default(str_value("always")),
        Key::new("stop_on_fail", ValueType::Bool).default(Value::Bool(false)),
        Key::new(
            "instances",
            ValueType::Or(
                Box::new(ValueType::Int {
                    min: 1,
                    max: MAX_INSTANCES,
                }),
                vec!["auto".into()],
            ),
        )
        .default(Value::Int(1)),
        Key::new("icon", ValueType::string()).default(str_value("🔹")),
        Key::new("description", ValueType::string()),
    ])
}

/// `service(kind) { … }` for trigger `kind` (§12.1, §12.6): the reserved keys, `on_run`
/// passed what the kind passes, then the kind's own keys and hooks.
pub fn service(kind: &KindSchema) -> Schema {
    let mut schema = service_reserved();
    for key in &mut schema.keys {
        if let ValueType::Slot(sig) = &mut key.ty {
            if sig.timing == Timing::Run {
                sig.params = kind.on_run.clone();
            }
        }
    }
    schema.with(&kind.settings)
}

/// The compiled-in trigger kinds (§13).
pub const TRIGGER_KINDS: [&str; 7] = [
    "interval", "daily", "hourly", "monthly", "fswatch", "webhook", "manual",
];

/// The day tokens of a `monthly` trigger besides ints (§13.4): `last`, and every
/// `<ordinal>_<weekday>`.
pub fn monthly_day_words() -> Vec<String> {
    let mut words = vec!["last".to_string()];
    for ordinal in ["first", "second", "third", "fourth", "fifth", "last"] {
        for day in WEEKDAYS.iter().chain(&["weekday"]) {
            words.push(format!("{ordinal}_{day}"));
        }
    }
    words
}

/// Compiled-in trigger `kind`'s schema (§13.1-§13.7), with its `on_run`'s parameters
/// (§12.6). None of them claims.
pub fn trigger(kind: &str) -> Option<KindSchema> {
    let strings = || ValueType::list(ValueType::string());
    let days = || Key::new("days", ValueType::list(ValueType::words(&WEEKDAYS)));
    let timezone = || Key::new("timezone", ValueType::string());
    let catch_up = || Key::new("catch_up", ValueType::Bool).default(Value::Bool(false));
    let at = || Key::new("at", strings()).required();
    let keys = match kind {
        "interval" => vec![
            Key::new("every", ValueType::Duration).jitter().required(),
            catch_up(),
        ],
        "daily" => vec![at(), days(), timezone(), catch_up()],
        "hourly" => vec![
            at(),
            Key::new("between", strings()),
            days(),
            timezone(),
            catch_up(),
        ],
        "monthly" => vec![
            Key::new(
                "day",
                ValueType::list(ValueType::Or(
                    Box::new(ValueType::Int { min: 1, max: 31 }),
                    monthly_day_words(),
                )),
            )
            .required(),
            at(),
            timezone(),
            catch_up(),
        ],
        "fswatch" => vec![
            Key::new("paths", ValueType::list(ValueType::Str(StrRule::Relative))).required(),
            Key::new(
                "events",
                ValueType::list(ValueType::words(&["create", "modify", "delete"])),
            ),
            Key::new("match", strings()),
            Key::new("ignore", strings()),
            Key::new("debounce", ValueType::Duration).default(ms(500)),
        ],
        "webhook" => vec![
            Key::new("secret", ValueType::string()).required(),
            Key::new("listen", ValueType::string()).default(str_value("127.0.0.1:8787")),
        ],
        "manual" => Vec::new(),
        _ => return None,
    };
    let mut on_run = run_params(None);
    match kind {
        "fswatch" => on_run.push(SlotParam::new(
            "changes",
            Type::List(Box::new(Type::String)),
        )),
        "webhook" => on_run.push(SlotParam::new("request", Type::WebhookRequest)),
        _ => {}
    }
    Some(KindSchema {
        settings: Schema::new(keys),
        on_run,
        claims: false,
        reply: BTreeMap::new(),
    })
}

/// The keys afkd reads from every claim-bearing trigger kind (§13.8).
pub fn claim_common() -> Schema {
    Schema::new(vec![
        Key::new("poll_interval", ValueType::Duration)
            .jitter()
            .default(ms(30 * SECOND)),
        Key::new(
            "max_attempts",
            ValueType::Int {
                min: 1,
                max: i64::MAX,
            },
        )
        .default(Value::Int(1)),
    ])
}

/// A plugin's `kind` as afkd checks it: a claim-bearing trigger gets afkd's claim keys
/// (§13.8) and a worker afkd's common keys (§9.1), each shadowing a manifest key of the
/// same name.
pub fn plugin_kind(kind: &KindSchema, worker: bool) -> KindSchema {
    let afkd = if worker {
        worker_common()
    } else if kind.claims {
        claim_common()
    } else {
        Schema::default()
    };
    KindSchema {
        settings: afkd.with(&kind.settings),
        on_run: kind.on_run.clone(),
        claims: kind.claims && !worker,
        reply: kind.reply.clone(),
    }
}

/// The `daemon { … }` block (§17.1).
pub fn daemon() -> Schema {
    Schema::new(vec![
        Key::new("runs_dir", ValueType::Str(StrRule::Absolute)),
        Key::new("listen", ValueType::string()),
        Key::new("password", ValueType::Password { open: true }),
    ])
}

/// The client file `top.afkd` (§17.2). `keys` is checked for shape only: its scopes,
/// actions and chords are the keymap's.
pub fn top() -> Schema {
    Schema::new(vec![
        Key::new("endpoint", ValueType::string()),
        Key::new("password", ValueType::Password { open: false }),
        Key::new("color", ValueType::words(&["ansi", "truecolor", "auto"]))
            .default(str_value("ansi")),
        Key::new(
            "keys",
            ValueType::Tree(Box::new(ValueType::list(ValueType::string()))),
        ),
    ])
}

// --- The shared key-level check -------------------------------------------------------

/// What [`check_body`] needs from where the body lives: how to type, evaluate and
/// resolve its values, and where its diagnostics go.
pub(crate) trait SettingsCx<'a> {
    /// `expr`'s type, `expected` giving an empty literal its type. What is wrong inside
    /// `expr` is reported here; a mismatch with `expected` is the caller's.
    fn ty(&mut self, expr: &'a Expr, expected: Option<&Type>) -> Type;
    /// `expr`'s value, when known at load.
    fn value(&mut self, expr: &'a Expr) -> Option<Value>;
    /// The variable `expr` reads, when it is `env.get(name)` with its name known at load.
    fn env_read(&mut self, expr: &'a Expr) -> Option<String>;
    /// Whether bare `name`, written at `span`, names something here, so it is not an
    /// unknown word.
    fn resolves(&self, name: &str, span: Span) -> bool;
    /// Reports bare `name`, written at `span`, when it names a std package, which the
    /// resolver leaves to a setting's schema in case it is one of the key's words: whether
    /// it did.
    fn std_package(&mut self, name: &str, span: Span) -> bool;
    /// Reports `expr`, a value of setting `key` or an item or entry of one, as of type
    /// `found` where `want` is.
    fn mismatch(&mut self, expr: &'a Expr, key: &Key, want: &Type, found: &Type);
    /// The hint for bare `name`, which names nothing, where a value of `ty` is wanted.
    fn near(&self, name: &str, ty: &ValueType) -> Option<String>;
    /// Walks code slot `key`'s statements, with the parameters slot `written` declares,
    /// or with every one `sig` passes when the slot was written without its parentheses.
    fn code(&mut self, key: &Key, sig: &SlotSig, written: Option<&'a ast::Slot>, block: &'a Block);
    /// Types a value whose key is unknown or misshapen, for its own consistency only.
    fn untyped(&mut self, value: &'a SettingValue);
    /// `(path:line)` for `span`.
    fn at(&self, span: Span) -> String;
    /// The source text `span` covers.
    fn text(&self, span: Span) -> String;
    fn push(&mut self, diagnostic: Diagnostic);
}

/// Where a body is, for the messages [`check_body`] writes.
pub(crate) struct BodySite<'s> {
    /// How a message names the body: `service(daily)`, `agent(codex)`, `sandbox`,
    /// `daemon`, `top.afkd`.
    pub(crate) what: String,
    /// Where a missing required key is reported.
    pub(crate) span: Span,
    /// Another kind's name and schema, to note a key valid there but not here.
    pub(crate) other: Option<(&'s str, &'s Schema)>,
}

/// Checks `body` against `schema`: every rule of a setting that holds wherever the body
/// lives. Returns each set key's first setting, by name.
pub(crate) fn check_body<'a, 'b, C: SettingsCx<'a>>(
    cx: &mut C,
    body: &'a Body,
    schema: &Schema,
    site: &BodySite<'b>,
) -> HashMap<&'a str, &'a Setting> {
    let mut seen: HashMap<&'a str, &'a Setting> = HashMap::new();
    let names = schema.names();
    // The keys a misspelt one is nearest to, which it stands for.
    let mut misspelt: Vec<&str> = Vec::new();
    for setting in &body.settings {
        let name = setting.key.name.as_str();
        let Some(key) = schema.key(name) else {
            misspelt.extend(nearest(name, &names));
            unknown_key(cx, setting, schema, site);
            cx.untyped(&setting.value);
            continue;
        };
        if let Some(first) = seen.get(name) {
            let note = format!("the first is here {}", cx.at(first.key.span));
            cx.push(
                Diagnostic::error(setting.key.span, format!("setting \"{name}\" is set twice"))
                    .note(note)
                    .hint("remove one of them"),
            );
        } else {
            seen.insert(name, setting);
        }
        check_setting(cx, key, setting);
    }
    for key in schema.keys.iter().filter(|k| k.required) {
        let name = key.name.as_str();
        if seen.contains_key(name) || misspelt.contains(&name) {
            continue;
        }
        let hint = match &key.ty {
            ValueType::Slot(sig) => format!("add {} {{ … }}", sig.head(name)),
            ty => format!("add {name} {}", example(ty)),
        };
        cx.push(
            Diagnostic::error(
                site.span,
                format!("missing required setting \"{name}\" for {}", site.what),
            )
            .hint(hint),
        );
    }
    seen
}

fn unknown_key<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    setting: &'a Setting,
    schema: &Schema,
    site: &BodySite<'_>,
) {
    let name = setting.key.name.as_str();
    let mut diag = Diagnostic::error(
        setting.key.span,
        format!("unknown setting \"{name}\" for {}", site.what),
    );
    diag = match site.other {
        Some((kind, other)) if other.key(name).is_some() => diag
            .note(format!("{name} is a setting of {kind}"))
            .hint(format!("remove it, or declare agent({kind})")),
        _ => {
            let names = schema.names();
            match nearest(name, &names) {
                Some(near) => diag.hint(format!("did you mean \"{near}\"?")),
                None => {
                    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
                    diag.hint(format!("its settings are {}", or_list(&names)))
                }
            }
        }
    };
    cx.push(diag);
}

/// One setting of a known key: its shape, then its value.
fn check_setting<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, setting: &'a Setting) {
    let name = key.name.as_str();
    match (&key.ty, &setting.value) {
        // Its type's own error explains whatever it is set to.
        (ValueType::Unread, value) => cx.untyped(value),
        (ValueType::Slot(sig), SettingValue::Slot(slot)) => {
            cx.code(key, sig, Some(slot), &slot.body);
        }
        (ValueType::Slot(sig), SettingValue::Block(block)) => {
            cx.push(
                Diagnostic::error(
                    setting.key.span,
                    format!("slot \"{name}\" needs parentheses"),
                )
                .hint(format!("write {} {{ … }}", sig.head(name))),
            );
            cx.code(key, sig, None, block);
        }
        (ValueType::Slot(sig), value) => {
            cx.push(
                Diagnostic::error(value.span(), format!("{name} is a code slot"))
                    .hint(format!("write {} {{ statements }}", sig.head(name))),
            );
            cx.untyped(value);
        }
        (_, value @ SettingValue::Slot(slot)) => {
            cx.push(
                Diagnostic::error(
                    slot.params_span,
                    format!("\"{name}\" is not a code slot: only a slot takes parameters"),
                )
                .hint(format!("drop the parameters: {name} …")),
            );
            cx.untyped(value);
        }
        (ValueType::Tree(leaf), SettingValue::Body(body)) => tree(cx, key, body, leaf),
        (ValueType::Tree(_) | ValueType::Map(..), SettingValue::Block(block))
            if block.stmts.is_empty() => {}
        (ValueType::Tree(_), value) => {
            cx.push(
                Diagnostic::error(value.span(), format!("{name} takes a settings body"))
                    .hint(format!("write {name} {{ key value … }}")),
            );
            cx.untyped(value);
        }
        (ty, SettingValue::Block(_) | SettingValue::Body(_)) => {
            let value = &setting.value;
            cx.push(
                Diagnostic::error(
                    value.span(),
                    format!("{name} takes a value, not a {{ … }} block"),
                )
                .hint(format!("write {name} {}", example(ty))),
            );
            cx.untyped(value);
        }
        (_, SettingValue::Jitter { lo, hi, span }) => {
            if !key.jitter {
                let hint = if key.ty == ValueType::Duration {
                    "write one duration"
                } else {
                    "write one value"
                };
                cx.push(
                    Diagnostic::error(*span, format!("{name} takes no jitter range")).hint(hint),
                );
                cx.untyped(&setting.value);
                return;
            }
            jitter(cx, key, lo, hi, *span);
        }
        (ty, SettingValue::Expr(expr)) => check_value(cx, key, expr, ty, &key.name),
    }
}

/// `lo~hi` of setting `key`: two durations, `lo < hi` (§2.6).
fn jitter<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, lo: &'a Expr, hi: &'a Expr, span: Span) {
    let mut fits = true;
    for end in [lo, hi] {
        let ty = cx.ty(end, Some(&Type::Duration));
        if !ty.fits(&Type::Duration) {
            cx.mismatch(end, key, &Type::Duration, &ty);
            fits = false;
        }
    }
    if !fits {
        return;
    }
    let (Some(Value::Duration(low)), Some(Value::Duration(high))) = (cx.value(lo), cx.value(hi))
    else {
        return;
    };
    if low == high {
        cx.push(
            Diagnostic::error(span, "a jitter range needs two different durations")
                .hint("write one duration for a fixed value"),
        );
    } else if low > high {
        let (lo, hi) = (cx.text(lo.span), cx.text(hi.span));
        cx.push(
            Diagnostic::error(span, "a jitter range runs from low to high")
                .hint(format!("write {hi}~{lo}")),
        );
    }
}

/// `expr`, a setting's value or an item or entry of one, against `ty`. A hint writes
/// `write` ahead of a word: the key for a whole value or a list item, and the entry's
/// `key:` for a map entry.
fn check_value<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    ty: &ValueType,
    write: &str,
) {
    let name = key.name.as_str();
    match ty {
        ValueType::Enum(words) | ValueType::Or(_, words)
            if dotted_word(cx, name, expr, words, write) => {}
        ValueType::Enum(words) => enum_word(cx, name, expr, words, write),
        ValueType::Or(base, words) => {
            if !or_word(cx, name, expr, base, words, write) {
                scalar(cx, key, expr, base, words);
            }
        }
        ValueType::List(item) => match &expr.kind {
            ExprKind::List(items) => {
                for value in items {
                    check_value(cx, key, value, item, write);
                }
            }
            _ => list_value(cx, key, expr, item, false),
        },
        ValueType::Map(item, keys) => match &expr.kind {
            ExprKind::Map(entries) => {
                for entry in entries {
                    if *keys == MapKeys::EnvNames && !is_env_name(&entry.key.name) {
                        cx.push(
                            Diagnostic::error(
                                entry.key.span,
                                format!(
                                    "\"{}\" is not an environment variable name",
                                    entry.key.name
                                ),
                            )
                            .note("a name is letters, digits and _, not starting with a digit")
                            .hint(format!("write {}", env_name(&entry.key.name))),
                        );
                    }
                    let entry_key = format!("{}:", cx.text(entry.key.span));
                    check_value(cx, key, &entry.value, item, &entry_key);
                }
            }
            _ => scalar(cx, key, expr, ty, &[]),
        },
        // Ahead of a list of bare words, which would take `nil` for an item.
        ValueType::Optional(..) if is_nil(expr) => {
            cx.ty(expr, ty.ty().as_ref());
        }
        ValueType::Optional(inner, _) => match (&**inner, &expr.kind) {
            (ValueType::List(item), kind) if !matches!(kind, ExprKind::List(_)) => {
                list_value(cx, key, expr, item, true)
            }
            (ValueType::Map(..), kind) if !matches!(kind, ExprKind::Map(_)) => {
                scalar(cx, key, expr, ty, &[])
            }
            _ => check_value(cx, key, expr, inner, write),
        },
        ValueType::Password { open } => password(cx, key, expr, *open),
        _ => scalar(cx, key, expr, ty, &[]),
    }
}

/// A list key's value written as something other than a list: a lone item, which is
/// a list of one, or a value that already is a list, such as a constant (§4.3); where
/// `optional`, the list may be `nil`, and so may the lone item.
fn list_value<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    item: &ValueType,
    optional: bool,
) {
    // A list of bare words holds nothing else, so a lone value is an item; a lone `nil`
    // is the list's value, not an item's, as for any `list[T?]`.
    let words = match item {
        ValueType::Enum(_) => true,
        ValueType::Optional(words, _) => matches!(**words, ValueType::Enum(_)) && !is_nil(expr),
        _ => false,
    };
    if words {
        check_value(cx, key, expr, item, &key.name);
        return;
    }
    if let ValueType::Or(base, words) = item {
        if dotted_word(cx, &key.name, expr, words, &key.name)
            || or_word(cx, &key.name, expr, base, words, &key.name)
        {
            return;
        }
    }
    if let ExprKind::Name(word) = &expr.kind {
        if !cx.resolves(word, expr.span) {
            unknown_word(cx, word, expr.span, item);
            return;
        }
        if cx.std_package(word, expr.span) {
            return;
        }
    }
    let list = ValueType::list(item.clone());
    let want = list.ty().unwrap_or(Type::Unknown);
    let want = if optional { Type::optional(want) } else { want };
    let found = cx.ty(expr, Some(&want));
    let lone = if optional { found.non_nil() } else { &found };
    let rules = if found.fits(&want) {
        &list
    } else if !matches!(lone, Type::List(_)) && item.ty().is_some_and(|t| lone.fits(&t)) {
        item
    } else {
        cx.mismatch(expr, key, &want, &found);
        return;
    };
    if let Some(value) = cx.value(expr) {
        value_rules(cx, key, expr.span, &value, rules, &[]);
    }
}

/// The bare-word spellings of a value of setting `key`, which takes a `base` value or
/// one of `words`, before it is typed: whether one settled it, valid or reported.
fn or_word<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &str,
    expr: &'a Expr,
    base: &ValueType,
    words: &[String],
    write: &str,
) -> bool {
    if let ExprKind::Name(word) = &expr.kind {
        if words.contains(word) {
            return true;
        }
        if !cx.resolves(word, expr.span) {
            let base = base.ty().map_or_else(String::new, |ty| format!("{ty} or "));
            let takes = format!("{key} takes {base}{}", or_list(words));
            cx.push(word_error(expr.span, key, word, words, takes, write));
            return true;
        }
    }
    if base.ty() != Some(Type::String) {
        if let Some(word) = quoted_word(expr, words) {
            cx.push(
                Diagnostic::error(expr.span, format!("{word} is a bare word here"))
                    .hint(format!("write {word}, without quotes")),
            );
            return true;
        }
    }
    false
}

/// A value of a key or item that takes no bare words (beyond `words`): typed against
/// `ty`, then judged by its value.
fn scalar<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    ty: &ValueType,
    words: &[String],
) {
    if let ExprKind::Name(word) = &expr.kind {
        if !cx.resolves(word, expr.span) {
            unknown_word(cx, word, expr.span, ty);
            return;
        }
        if cx.std_package(word, expr.span) {
            return;
        }
    }
    let want = ty.ty().unwrap_or(Type::Unknown);
    let found = cx.ty(expr, Some(&want));
    if !found.fits(&want) {
        cx.mismatch(expr, key, &want, &found);
        return;
    }
    if let Some(value) = cx.value(expr) {
        value_rules(cx, key, expr.span, &value, ty, words);
    }
}

const LEAVE_OUT: &str = "leave password out to be prompted for it";
const NIL_NOTE: &str = "only password nil, written as the value, binds unauthenticated, so no environment variable can open the endpoint";

/// A `password`'s value (§17.1, §17.2): a non-empty string, or, where `open`, `nil`
/// written as the value. A bare `none` is the old spelling of that `nil`. A `string?`
/// types where `open`, so its value, not its type, says whether it is `nil`.
fn password<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, expr: &'a Expr, open: bool) {
    if let ExprKind::Name(word) = &expr.kind {
        if !cx.resolves(word, expr.span) {
            match (word.as_str(), open) {
                ("none", true) => cx.push(
                    Diagnostic::error(expr.span, "password takes a string or nil, not none")
                        .note("password nil binds the TCP endpoint unauthenticated, and a quoted \"none\" is a literal password")
                        .hint("write nil"),
                ),
                ("none", false) => cx.push(
                    Diagnostic::error(expr.span, "password takes a string, not none")
                        .hint(LEAVE_OUT),
                ),
                _ => unknown_word(cx, word, expr.span, &ValueType::string()),
            }
            return;
        }
        if cx.std_package(word, expr.span) {
            return;
        }
    }
    if is_nil(expr) {
        if !open {
            cx.push(
                Diagnostic::error(expr.span, "password takes a string, not nil").hint(LEAVE_OUT),
            );
        }
        return;
    }
    if open {
        if let Some(nil) = written_nil(expr) {
            cx.push(
                Diagnostic::error(nil.span, "a computed password cannot be nil")
                    .note(NIL_NOTE)
                    .hint("fall back to a non-empty password, or write password nil to bind unauthenticated"),
            );
            operands(cx, expr);
            return;
        }
    }
    let typed = if open {
        Type::optional(Type::String)
    } else {
        Type::String
    };
    let found = cx.ty(expr, Some(&typed));
    if !found.fits(&typed) {
        cx.mismatch(expr, key, &Type::String, &found);
        return;
    }
    match cx.value(expr) {
        Some(Value::Nil) => {
            let (message, set) = match env_cause(cx, expr) {
                Some(var) => (format!("password is nil: {var} is unset"), var),
                None => (
                    "password is nil at load".to_string(),
                    "a password".to_string(),
                ),
            };
            cx.push(
                Diagnostic::error(expr.span, message)
                    .note(NIL_NOTE)
                    .hint(format!(
                        "set {set}, or write password nil to bind unauthenticated"
                    )),
            );
        }
        Some(Value::Str(text)) if text.is_empty() => {
            let message = match env_cause(cx, expr) {
                Some(var) => format!("password is empty: {var} is set but empty"),
                None => "password is empty".to_string(),
            };
            let diag = Diagnostic::error(expr.span, message);
            cx.push(if open {
                diag.hint("set a non-empty password, or password nil to bind unauthenticated")
            } else {
                diag.note("the daemon refuses an empty password, so it could never log in")
                    .hint(LEAVE_OUT)
            });
        }
        _ => {}
    }
}

/// The `nil` written inside password `expr`, through parentheses and either side of
/// `??`: the one way a load-time `string?` takes it in.
fn written_nil(expr: &Expr) -> Option<&Expr> {
    match &expr.kind {
        ExprKind::Nil => Some(expr),
        ExprKind::Paren(inner) => written_nil(inner),
        ExprKind::Binary {
            op: ast::BinaryOp::Coalesce,
            lhs,
            rhs,
            ..
        } => written_nil(lhs).or_else(|| written_nil(rhs)),
        _ => None,
    }
}

/// Types each operand of password `expr`'s `??` chain but its `nil`s, reported already, for
/// what is wrong inside them.
fn operands<'a, C: SettingsCx<'a>>(cx: &mut C, expr: &'a Expr) {
    match &expr.kind {
        ExprKind::Nil => {}
        ExprKind::Paren(inner) => operands(cx, inner),
        ExprKind::Binary {
            op: ast::BinaryOp::Coalesce,
            lhs,
            rhs,
            ..
        } => {
            operands(cx, lhs);
            operands(cx, rhs);
        }
        _ => {
            cx.ty(expr, None);
        }
    }
}

/// The variable `expr`'s load-time value comes from, when `expr` reads it itself: an
/// `env.get(…)`, or the side of a `??` its value is taken from.
fn env_cause<'a, C: SettingsCx<'a>>(cx: &mut C, expr: &'a Expr) -> Option<String> {
    let expr = strip_parens(expr);
    if let Some(name) = cx.env_read(expr) {
        return Some(name);
    }
    let ExprKind::Binary {
        op: ast::BinaryOp::Coalesce,
        lhs,
        rhs,
        ..
    } = &expr.kind
    else {
        return None;
    };
    match cx.value(lhs) {
        Some(Value::Nil) => env_cause(cx, rhs),
        _ => env_cause(cx, lhs),
    }
}

/// What a known value must be beyond its type: in range, or a path of the right form.
fn value_rules<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    span: Span,
    value: &Value,
    ty: &ValueType,
    words: &[String],
) {
    let name = key.name.as_str();
    match (ty, value) {
        (ValueType::Int { min, max }, Value::Int(n)) if !(min..=max).contains(&n) => {
            let or = if words.is_empty() {
                String::new()
            } else {
                format!(" or {}", or_list(words))
            };
            let message = if *max == i64::MAX {
                format!("{name} must be at least {min}{or}, not {n}")
            } else {
                format!("{name} must be {min} to {max}{or}, not {n}")
            };
            cx.push(Diagnostic::error(span, message));
        }
        (ValueType::Str(rule), Value::Str(text)) => match rule {
            StrRule::Any => {}
            StrRule::Absolute if !text.starts_with('/') => cx.push(
                Diagnostic::error(
                    span,
                    format!("{name} takes an absolute path, not \"{text}\""),
                )
                .hint("start it with /; a relative path, \".\" included, is an error here"),
            ),
            StrRule::Relative if text.starts_with('~') => cx.push(
                Diagnostic::error(span, format!("a path in {name} cannot start with ~"))
                    .hint("write \"#{HOME}/…\", with HOME :: env.get(\"HOME\") ?? \"/root\""),
            ),
            StrRule::Absolute | StrRule::Relative => {}
        },
        (ValueType::List(item), Value::List(items)) => {
            for value in items {
                value_rules(cx, key, span, value, item, words);
            }
        }
        (ValueType::Or(base, words), value) => value_rules(cx, key, span, value, base, words),
        (ValueType::Optional(inner, _), value) => value_rules(cx, key, span, value, inner, words),
        _ => {}
    }
}

/// Whether `expr` is `run.scratch_dir`: a sandbox's listed scratch dir, which every
/// sandbox binds already (§10.1), where no `run` is in scope.
pub(crate) fn listed_scratch(expr: &Expr) -> bool {
    let ExprKind::Field { base, member } = &expr.kind else {
        return false;
    };
    matches!(&base.kind, ExprKind::Name(name) if name == "run")
        && matches!(member, Member::Name(field) if field.name == "scratch_dir")
}

/// `expr`, an item of a list of `item`, when it is one of the key's bare words: any bare
/// name where `item` is an enum, even one a constant has, and one of its words where
/// `item` takes a value or words (§5.2, §17.1).
pub(crate) fn item_word<'e>(item: &ValueType, expr: &'e Expr) -> Option<&'e str> {
    match (item, &expr.kind) {
        (ValueType::Enum(_), ExprKind::Name(word)) => Some(word),
        (ValueType::Or(_, words), ExprKind::Name(word)) if words.contains(word) => Some(word),
        _ => None,
    }
}

/// The value of a list key written as something other than a list or one of its bare
/// words (§4.3), `value`, as the list it means: a list as itself, anything else as the
/// list of it, shaped as a list of words is where `item` takes words.
pub(crate) fn lone_value(item: &ValueType, value: Value) -> ir::SettingValue {
    match value {
        list @ Value::List(_) => ir::SettingValue::Value(list),
        one if matches!(item, ValueType::Enum(_) | ValueType::Or(..)) => {
            ir::SettingValue::List(vec![ir::SettingValue::Value(one)])
        }
        one => ir::SettingValue::Value(Value::List(vec![one])),
    }
}

/// Whether `expr` is a `.word`, the code spelling of an enum value, where setting `key`
/// takes a bare word: reported once, with the bare spelling when it is one of `words`.
/// The hint writes `write` ahead of the bare word: the key for a whole value or a list
/// item, and the entry's `key:` for a map entry.
fn dotted_word<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &str,
    expr: &Expr,
    words: &[String],
    write: &str,
) -> bool {
    let ExprKind::EnumValue(member) = &expr.kind else {
        return false;
    };
    let word = member.name.as_str();
    let diag = if words.iter().any(|w| w == word) {
        Diagnostic::error(expr.span, format!(".{word} is written bare in a setting"))
            .hint(format!("write {write} {word}"))
    } else {
        let takes = format!("{key} takes {}", or_list(words));
        word_error(expr.span, key, word, words, takes, write)
            .note("a setting's word is written bare, without the leading dot")
    };
    cx.push(diag);
    true
}

/// A value that must be one of `words`, written bare.
fn enum_word<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &str,
    expr: &'a Expr,
    words: &[String],
    write: &str,
) {
    match &expr.kind {
        ExprKind::Name(word) if words.contains(word) => {}
        ExprKind::Name(word) if !cx.resolves(word, expr.span) => {
            let takes = format!("{key} takes {}", or_list(words));
            cx.push(word_error(expr.span, key, word, words, takes, write));
        }
        _ => {
            if let Some(word) = quoted_word(expr, words) {
                cx.push(
                    Diagnostic::error(expr.span, format!("{word} is a bare word here"))
                        .hint(format!("write {word}, without quotes")),
                );
                return;
            }
            if !matches!(expr.kind, ExprKind::Name(_)) {
                cx.ty(expr, None);
            }
            cx.push(
                Diagnostic::error(expr.span, format!("{key} takes a bare word"))
                    .hint(format!("write one of {}", or_list(words))),
            );
        }
    }
}

/// Bare `word`, which names nothing, where a value of `ty` is wanted.
fn unknown_word<'a, C: SettingsCx<'a>>(cx: &mut C, word: &str, span: Span, ty: &ValueType) {
    let mut diag = Diagnostic::error(span, format!("unknown name \"{word}\""));
    let hint = match (ty, word) {
        (_, word) if null_word(word) => Some(NO_NULL.to_string()),
        (ValueType::Str(_), _) => Some(format!("a string is quoted: \"{word}\"")),
        (ValueType::Bool, word) => boolean_spelling(word)
            .map(|b| format!("did you mean \"{b}\"?"))
            .or_else(|| cx.near(word, ty)),
        _ => cx.near(word, ty),
    };
    diag = diag.hint(hint.unwrap_or_else(|| match ty {
        ValueType::Sandbox => format!("declare it: {word} :: sandbox {{ … }}"),
        ValueType::Queue => format!("declare it: {word} :: queue {{ … }}"),
        ty => format!("write {}", example(ty)),
    }));
    cx.push(diag);
}

/// A `top.afkd` `keys` body: nested bodies whose leaves take `leaf`, each checked
/// under its own name.
fn tree<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, body: &'a Body, leaf: &ValueType) {
    for setting in &body.settings {
        match &setting.value {
            SettingValue::Body(inner) => tree(cx, key, inner, leaf),
            SettingValue::Block(block) if block.stmts.is_empty() => {}
            SettingValue::Expr(expr) => {
                let named = Key {
                    name: setting.key.name.clone(),
                    ty: leaf.clone(),
                    ..key.clone()
                };
                check_value(cx, &named, expr, leaf, &named.name);
            }
            value => {
                let name = &setting.key.name;
                cx.push(
                    Diagnostic::error(value.span(), format!("{name} takes a list of chords"))
                        .hint(format!("write {name} \"ctrl-x\"")),
                );
            }
        }
    }
}

/// A plain string literal's text, when it is one of `words`.
fn quoted_word<'w>(expr: &Expr, words: &'w [String]) -> Option<&'w str> {
    let ExprKind::Str(lit) = &expr.kind else {
        return None;
    };
    let text = lit.plain()?;
    words.iter().find(|w| **w == text).map(String::as_str)
}

fn strs(words: &[String]) -> Vec<&str> {
    words.iter().map(String::as_str).collect()
}

/// `key has no value "word"` at `span`, where one of `words` is wanted: the nearest of
/// them, or the first written out after `write`, with the note `takes` saying what `key`
/// takes.
pub(crate) fn word_error(
    span: Span,
    key: &str,
    word: &str,
    words: &[String],
    takes: String,
    write: &str,
) -> Diagnostic {
    let hint = match (nearest(word, &strs(words)), words.first()) {
        (Some(near), _) => format!("did you mean \"{near}\"?"),
        (None, Some(first)) => format!("write one of its words, such as {write} {first}"),
        (None, None) => format!("{key} takes no bare word"),
    };
    Diagnostic::error(span, format!("{key} has no value \"{word}\""))
        .hint(hint)
        .note(takes)
}

/// A value of `ty`, as a hint writes one: `"…"`, `1`, `5m`, an enum's first word; a
/// list's as its one item.
fn example(ty: &ValueType) -> String {
    match ty {
        ValueType::Int { min, max } if (min..=max).contains(&&1) => "1".into(),
        ValueType::Int { min, .. } => min.to_string(),
        ValueType::Float => "1.5".into(),
        ValueType::Bool => "true".into(),
        ValueType::Str(StrRule::Absolute) => "\"/…\"".into(),
        ValueType::Str(_) | ValueType::Password { .. } => "\"…\"".into(),
        ValueType::Duration => "5m".into(),
        ValueType::Enum(words) | ValueType::Or(_, words) => {
            words.first().cloned().unwrap_or_else(|| "…".into())
        }
        ValueType::List(item) | ValueType::Optional(item, _) => example(item),
        ValueType::Map(..) | ValueType::Tree(_) => "{ … }".into(),
        ValueType::Sandbox => "<sandbox>".into(),
        ValueType::Queue => "<queue>".into(),
        ValueType::Slot(sig) => format!("{} {{ … }}", sig.head("")),
        ValueType::Typed(ty) => match ty.non_nil() {
            Type::Int => "1".into(),
            Type::Float => "1.5".into(),
            Type::Bool => "true".into(),
            Type::String => "\"…\"".into(),
            Type::Duration => "5m".into(),
            Type::List(_) => "[ … ]".into(),
            _ => "…".into(),
        },
        ValueType::Unread => "…".into(),
    }
}

/// `name` as an environment variable name: every other character `_`, and `_` before a
/// leading digit.
fn env_name(name: &str) -> String {
    let fixed: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if fixed.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{fixed}")
    } else {
        fixed
    }
}

/// `a, b or c`; a long list is cut short.
pub(crate) fn or_list(words: &[String]) -> String {
    const SHOWN: usize = 12;
    match words {
        [] => String::new(),
        [one] => one.clone(),
        _ if words.len() > SHOWN => format!("{}, …", words[..SHOWN].join(", ")),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// --- Settings files -------------------------------------------------------------------

/// Checks `top.afkd` (§17.2) against its schema, reading `env.get(…)` from `env`.
pub fn check_top(file: &SettingsFile, env: &dyn Fn(&str) -> Option<String>) -> Vec<Diagnostic> {
    let site = BodySite {
        what: "top.afkd".into(),
        span: Span::default(),
        other: None,
    };
    check_file(file, &top(), &site, env)
}

/// A `top.afkd` read by [`top_settings`]: its settings evaluated, and the fault that set
/// its `color` aside, if one did.
#[derive(Debug, Clone)]
pub struct TopRead {
    /// Every setting as written, in source order, `color` left out when it is faulty.
    pub settings: ir::Settings,
    /// The first error inside a `color` setting; the file is read without `color`.
    pub color_fault: Option<Diagnostic>,
}

/// Reads `top.afkd` (§17.2) as the client's settings, reading `env.get(…)` from `env`.
///
/// A bad `color` falls back on its own: when every error lies inside a `color` setting,
/// the rest of the file is still read and the first such error comes back as
/// [`TopRead::color_fault`]. Any other error, and any parse error, is `Err` with every
/// diagnostic of the file, the colour faults included, so the client falls back to its
/// defaults for the whole file.
pub fn top_settings(
    file: &SettingsFile,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<TopRead, Vec<Diagnostic>> {
    let is_error = |d: &Diagnostic| d.severity == Severity::Error;
    if file.diagnostics.iter().any(is_error) {
        return Err(file.diagnostics.clone());
    }
    let diags = check_top(file, env);
    let colors: Vec<Span> = file
        .body
        .settings
        .iter()
        .filter(|s| s.key.name == "color")
        .map(|s| s.span)
        .collect();
    let in_color = |d: &Diagnostic| {
        colors
            .iter()
            .any(|s| s.start <= d.span.start && d.span.end <= s.end)
    };
    let mut errors = diags.iter().filter(|d| is_error(d));
    if errors.clone().any(|d| !in_color(d)) {
        return Err(diags);
    }
    let color_fault = errors.next().cloned();
    let cx = FileCx {
        file,
        env,
        diags: Vec::new(),
    };
    let body = file
        .body
        .settings
        .iter()
        .filter(|s| color_fault.is_none() || s.key.name != "color");
    match cx.settings(body, Keys::Schema(&top())) {
        Ok(settings) => Ok(TopRead {
            settings,
            color_fault,
        }),
        Err(diagnostic) => Err(vec![diagnostic]),
    }
}

/// Reads settings-only `file`, which checked clean against `schema`, as what it sets: a
/// bare word as a word, every other value evaluated, `env.get(…)` read from `env` (§16.4).
pub(crate) fn file_settings(
    file: &SettingsFile,
    schema: &Schema,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ir::Settings, Diagnostic> {
    let cx = FileCx {
        file,
        env,
        diags: Vec::new(),
    };
    cx.settings(file.body.settings.iter(), Keys::Schema(schema))
}

/// Checks settings-only `file` against `schema`: its values are literals and `env.get(…)`
/// only (§16.4, §17.2).
pub(crate) fn check_file(
    file: &SettingsFile,
    schema: &Schema,
    site: &BodySite<'_>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Diagnostic> {
    let mut cx = FileCx {
        file,
        env,
        diags: Vec::new(),
    };
    check_body(&mut cx, &file.body, schema, site);
    let mut seen = std::collections::HashSet::new();
    let mut diags = cx.diags;
    diags.retain(|d| seen.insert((d.span.start, d.span.end, d.message.clone())));
    diags.sort_by_key(|d| d.span.start);
    diags
}

const FILE_VALUE: &str = "a settings file value is a literal or env.get(…)";

/// [`SettingsCx`] for a settings-only file: no names, no code, `env.get(…)` read at load.
struct FileCx<'f> {
    file: &'f SettingsFile,
    env: &'f dyn Fn(&str) -> Option<String>,
    diags: Vec<Diagnostic>,
}

impl FileCx<'_> {
    /// The variable name of `env.NAME`, an error now (§14.6), if `expr` is that: `env.get`
    /// and `env.vars` are functions.
    fn env_name(expr: &Expr) -> Option<&str> {
        let ExprKind::Field { base, member } = &expr.kind else {
            return None;
        };
        match (&base.kind, member) {
            (ExprKind::Name(ns), crate::ast::Member::Name(var))
                if ns == "env" && stdlib::lookup(Some("env"), &var.name).is_none() =>
            {
                Some(&var.name)
            }
            _ => None,
        }
    }

    /// The name argument of `env.get(name)` (§14.6), if `expr` is that call.
    fn env_get(expr: &Expr) -> Option<&Expr> {
        let ExprKind::Call { callee, args } = &expr.kind else {
            return None;
        };
        let ExprKind::Field { base, member } = &callee.kind else {
            return None;
        };
        match (&base.kind, member, args.as_slice()) {
            (ExprKind::Name(ns), crate::ast::Member::Name(f), [arg])
                if ns == "env"
                    && f.name == "get"
                    && arg.name.as_ref().is_none_or(|name| name.name == "name") =>
            {
                Some(&arg.value)
            }
            _ => None,
        }
    }

    /// `expr`, of type `found`, where a string is needed, with `hint` when there is one.
    fn not_a_string(&mut self, expr: &Expr, found: &Type, hint: Option<String>) {
        let mut diag = Diagnostic::error(expr.span, format!("expected string, found {found}"));
        if let Some(hint) = hint {
            diag = diag.hint(hint);
        }
        self.diags.push(diag);
    }

    /// A variable's value, when set.
    fn read(&self, name: &str) -> Option<String> {
        (self.env)(name)
    }

    fn typed(&mut self, expr: &Expr, expected: Option<&Type>) -> Type {
        match &expr.kind {
            ExprKind::Int(_) => Type::Int,
            ExprKind::Float(_) => Type::Float,
            ExprKind::Duration { .. } => Type::Duration,
            ExprKind::Bool(_) => Type::Bool,
            ExprKind::Str(lit) => {
                for part in &lit.parts {
                    if let StrPart::Interp(inner) = part {
                        let ty = self.typed(inner, None);
                        if !ty.interpolates() {
                            self.diags.push(
                                Diagnostic::error(
                                    inner.span,
                                    format!("cannot interpolate {}", with_article(&ty)),
                                )
                                .hint("#{…} takes a string, int, duration or bool"),
                            );
                        }
                    }
                }
                Type::String
            }
            ExprKind::Paren(inner) => self.typed(inner, expected),
            ExprKind::Unary {
                op: crate::ast::UnaryOp::Neg,
                operand,
            } if matches!(
                operand.kind,
                ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Duration { .. }
            ) =>
            {
                self.typed(operand, None)
            }
            ExprKind::List(items) => {
                let item = match expected {
                    Some(Type::List(item)) => Some((**item).clone()),
                    _ => None,
                };
                // Items of more than one type are not reported: a list typed whole here
                // is never where a list fits (a list key checks item by item), so the value
                // holding it is reported instead.
                let mut common: Option<Type> = None;
                for value in items {
                    let ty = self.typed(value, item.as_ref());
                    common = Some(match common {
                        None => ty,
                        Some(c) => c.join(&ty).unwrap_or(c),
                    });
                }
                match (common, expected) {
                    (Some(ty), _) => Type::List(Box::new(ty)),
                    (None, Some(ty @ Type::List(_))) => ty.clone(),
                    (None, _) => Type::List(Box::new(Type::Unknown)),
                }
            }
            ExprKind::Map(entries) => {
                let item = match expected {
                    Some(Type::Map(item)) => Some((**item).clone()),
                    _ => None,
                };
                let mut common: Option<Type> = None;
                for entry in entries {
                    let ty = self.typed(&entry.value, item.as_ref());
                    common = Some(match common {
                        None => ty,
                        Some(c) => c.join(&ty).unwrap_or(c),
                    });
                }
                match (common, expected) {
                    (Some(ty), _) => Type::Map(Box::new(ty)),
                    (None, Some(ty @ Type::Map(_))) => ty.clone(),
                    (None, _) => Type::Map(Box::new(Type::Unknown)),
                }
            }
            // A variable's value is a string, `nil` when it is unset (§14.6).
            ExprKind::Call { .. } if Self::env_get(expr).is_some() => {
                let name = Self::env_get(expr).expect("an env.get call");
                let ty = self.typed(name, Some(&Type::String));
                if !ty.fits(&Type::String) {
                    let shown = &self.file.source.text()[name.span.start..name.span.end];
                    let hint = mismatch_hint(shown, name, &Type::String, &ty);
                    self.not_a_string(name, &ty, hint);
                }
                Type::optional(Type::String)
            }
            // `left ?? right` (§6.4): the left side is a `string?`, and the right side the
            // string it falls back to, or a `string?` that chains on to another `??`.
            ExprKind::Binary {
                op: crate::ast::BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => {
                let left = self.typed(lhs, None);
                if !matches!(left, Type::Optional(_) | Type::Unknown) {
                    self.diags.push(
                        Diagnostic::error(lhs.span, "the left side of ?? is never nil")
                            .hint(NEVER_NIL_HINT),
                    );
                }
                let ty = self.typed(rhs, Some(&Type::String));
                if ty == Type::Unknown {
                    // A fallback already reported may be nil or not, so a `??` after it
                    // is not judged either.
                    Type::Unknown
                } else if ty.fits(&Type::String) {
                    Type::String
                } else if ty.fits(&Type::optional(Type::String)) {
                    ty
                } else {
                    let hint = "the default of a variable is a string: write \"…\"";
                    self.not_a_string(rhs, &ty, Some(hint.to_string()));
                    Type::String
                }
            }
            ExprKind::Field { .. } if Self::env_name(expr).is_some() => {
                let name = Self::env_name(expr).unwrap_or_default();
                self.diags.push(env_field(expr.span, "env", name));
                Type::Unknown
            }
            ExprKind::Error => Type::Unknown,
            _ => {
                self.diags.push(Diagnostic::error(expr.span, FILE_VALUE).hint(
                    "write the value itself, or env.get(\"NAME\") ?? … to read it from the environment",
                ));
                Type::Unknown
            }
        }
    }

    fn evaluate(&self, expr: &Expr) -> Option<Value> {
        Some(match &expr.kind {
            ExprKind::Int(n) => Value::Int(*n),
            ExprKind::Float(n) => Value::Float(*n),
            ExprKind::Duration { value, unit } => {
                Value::Duration(i64::try_from(value.checked_mul(unit.millis())?).ok()?)
            }
            ExprKind::Bool(b) => Value::Bool(*b),
            ExprKind::Str(lit) => {
                let mut text = String::new();
                for part in &lit.parts {
                    match part {
                        StrPart::Text(t) => text.push_str(t),
                        StrPart::Interp(inner) => {
                            text.push_str(&self.evaluate(inner)?.interp_text()?)
                        }
                    }
                }
                Value::Str(text)
            }
            ExprKind::Paren(inner) => self.evaluate(inner)?,
            ExprKind::Unary {
                op: crate::ast::UnaryOp::Neg,
                operand,
            } => match self.evaluate(operand)? {
                Value::Int(n) => Value::Int(n.checked_neg()?),
                Value::Float(n) => Value::Float(Float::new(-n.get())?),
                Value::Duration(ms) => Value::Duration(ms.checked_neg()?),
                _ => return None,
            },
            ExprKind::List(items) => Value::List(
                items
                    .iter()
                    .map(|v| self.evaluate(v))
                    .collect::<Option<_>>()?,
            ),
            ExprKind::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|e| Some((e.key.name.clone(), self.evaluate(&e.value)?)))
                    .collect::<Option<_>>()?,
            ),
            ExprKind::Call { .. } => {
                let Value::Str(name) = self.evaluate(Self::env_get(expr)?)? else {
                    return None;
                };
                self.read(&name).map_or(Value::Nil, Value::Str)
            }
            ExprKind::Binary {
                op: crate::ast::BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => match self.evaluate(lhs)? {
                Value::Nil => self.evaluate(rhs)?,
                left => left,
            },
            _ => return None,
        })
    }
}

/// What the keys of settings being read take.
#[derive(Clone, Copy)]
enum Keys<'k> {
    /// What their schema says.
    Schema(&'k Schema),
    /// A `keys` tree's leaf type, every one of them.
    Tree(&'k ValueType),
    /// Nothing known: the body of a key that takes none.
    Untyped,
}

impl FileCx<'_> {
    /// `settings`, which checked clean against `keys`, evaluated: a bare word as a word,
    /// a nested body as a tree, empty braces as an empty tree, a list key's lone value as
    /// the list it means, every other value as its value.
    fn settings<'s>(
        &self,
        settings: impl Iterator<Item = &'s Setting>,
        keys: Keys<'_>,
    ) -> Result<ir::Settings, Diagnostic> {
        let entries = settings
            .map(|setting| {
                let ty = match keys {
                    Keys::Schema(schema) => schema.key(&setting.key.name).map(|key| &key.ty),
                    Keys::Tree(leaf) => Some(leaf),
                    Keys::Untyped => None,
                };
                let value = match &setting.value {
                    SettingValue::Expr(expr) => self.value(ty, expr)?,
                    SettingValue::Body(body) => {
                        let inner = match (keys, ty) {
                            (Keys::Tree(_), _) => keys,
                            (_, Some(ValueType::Tree(leaf))) => Keys::Tree(leaf),
                            _ => Keys::Untyped,
                        };
                        ir::SettingValue::Tree(self.settings(body.settings.iter(), inner)?)
                    }
                    SettingValue::Block(_) => ir::SettingValue::Tree(ir::Settings::default()),
                    SettingValue::Jitter { span, .. } => {
                        return Err(Diagnostic::error(*span, FILE_VALUE))
                    }
                    // The parser rejects a slot in a settings file.
                    SettingValue::Slot(slot) => {
                        return Err(Diagnostic::error(slot.span, FILE_VALUE))
                    }
                };
                Ok(ir::Setting {
                    key: setting.key.name.clone(),
                    value,
                    line: self.file.source.position(setting.key.span.start).line,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(ir::Settings { entries })
    }

    /// `expr`, the value of a key taking `ty`, as `build.rs` shapes a setting: a bare
    /// word as a word, a list of words item by item, a list key's lone value as the list
    /// it means, anything else evaluated.
    fn value(&self, ty: Option<&ValueType>, expr: &Expr) -> Result<ir::SettingValue, Diagnostic> {
        let read = match (ty, &expr.kind) {
            (Some(ValueType::List(item)), ExprKind::List(items))
                if matches!(**item, ValueType::Enum(_) | ValueType::Or(..)) =>
            {
                let items = items.iter().map(|value| match item_word(item, value) {
                    Some(word) => Some(ir::SettingValue::Word(word.to_string())),
                    None => self.evaluate(value).map(ir::SettingValue::Value),
                });
                items.collect::<Option<_>>().map(ir::SettingValue::List)
            }
            (Some(ValueType::List(item)), kind) if !matches!(kind, ExprKind::List(_)) => {
                match item_word(item, expr) {
                    Some(word) => Some(ir::SettingValue::List(vec![ir::SettingValue::Word(
                        word.to_string(),
                    )])),
                    None => self.evaluate(expr).map(|value| lone_value(item, value)),
                }
            }
            (_, ExprKind::Name(word)) => Some(ir::SettingValue::Word(word.clone())),
            _ => self.evaluate(expr).map(ir::SettingValue::Value),
        };
        read.ok_or_else(|| Diagnostic::error(expr.span, "cannot read this value at load"))
    }
}

impl<'a> SettingsCx<'a> for FileCx<'a> {
    fn ty(&mut self, expr: &'a Expr, expected: Option<&Type>) -> Type {
        self.typed(expr, expected)
    }

    fn value(&mut self, expr: &'a Expr) -> Option<Value> {
        self.evaluate(expr)
    }

    fn env_read(&mut self, expr: &'a Expr) -> Option<String> {
        match self.evaluate(Self::env_get(expr)?)? {
            Value::Str(name) => Some(name),
            _ => None,
        }
    }

    fn resolves(&self, _name: &str, _span: Span) -> bool {
        false
    }

    fn std_package(&mut self, _name: &str, _span: Span) -> bool {
        false
    }

    fn mismatch(&mut self, expr: &'a Expr, key: &Key, want: &Type, found: &Type) {
        let shown = &self.file.source.text()[expr.span.start..expr.span.end];
        let takes = key.ty.ty().unwrap_or_else(|| want.clone());
        let mut diag = Diagnostic::error(expr.span, format!("expected {want}, found {found}"))
            .note(format!(
                "setting \"{}\" takes {}",
                key.name,
                with_article(&takes)
            ));
        // A settings file has no locals to check a `T?` in, so its one way out is `??`.
        let hint = match found {
            Type::Optional(item) if item.fits(want) => {
                let x = snippet(shown);
                Some(format!("{x} may be nil: give a fallback with {x} ?? …"))
            }
            _ => mismatch_hint(shown, expr, want, found),
        };
        if let Some(hint) = hint {
            diag = diag.hint(hint);
        }
        self.diags.push(diag);
    }

    fn near(&self, _name: &str, _ty: &ValueType) -> Option<String> {
        None
    }

    fn code(
        &mut self,
        _key: &Key,
        _sig: &SlotSig,
        _written: Option<&'a ast::Slot>,
        _block: &'a Block,
    ) {
        // The parser rejects code in a settings file, and no file schema has a slot.
    }

    fn untyped(&mut self, value: &'a SettingValue) {
        match value {
            SettingValue::Expr(expr) => {
                if !matches!(expr.kind, ExprKind::Name(_)) {
                    self.typed(expr, None);
                }
            }
            SettingValue::Jitter { lo, hi, .. } => {
                self.typed(lo, None);
                self.typed(hi, None);
            }
            SettingValue::Block(_) | SettingValue::Slot(_) => {}
            SettingValue::Body(body) => {
                for setting in &body.settings {
                    self.untyped(&setting.value);
                }
            }
        }
    }

    fn at(&self, span: Span) -> String {
        let source = &self.file.source;
        format!("({}:{})", source.path(), source.position(span.start).line)
    }

    fn text(&self, span: Span) -> String {
        self.file.source.text()[span.start..span.end].to_string()
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        self.diags.push(diagnostic);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every compiled-in schema, by name.
    fn all() -> Vec<(String, Schema)> {
        let mut out = vec![
            ("queue".to_string(), queue()),
            ("sandbox".to_string(), sandbox()),
            ("service".to_string(), service_reserved()),
            ("claims".to_string(), claim_common()),
            ("daemon".to_string(), daemon()),
            ("top".to_string(), top()),
        ];
        for kind in AGENT_KINDS {
            out.push((kind.to_string(), agent(kind).unwrap()));
        }
        for kind in TRIGGER_KINDS {
            out.push((kind.to_string(), trigger(kind).unwrap().settings));
        }
        out
    }

    /// Whether `value` is one `ty` admits, an enum word as a string.
    fn admits(ty: &ValueType, value: &Value) -> bool {
        match (ty, value) {
            (ValueType::Int { min, max }, Value::Int(n)) => (min..=max).contains(&n),
            (ValueType::Float, Value::Float(_))
            | (ValueType::Bool, Value::Bool(_))
            | (ValueType::Str(_), Value::Str(_))
            | (ValueType::Duration, Value::Duration(_)) => true,
            (ValueType::Enum(words), Value::Str(word)) => words.contains(word),
            (ValueType::Or(base, words), value) => {
                matches!(value, Value::Str(w) if words.contains(w)) || admits(base, value)
            }
            (ValueType::List(item), Value::List(items)) => items.iter().all(|v| admits(item, v)),
            (ValueType::Map(item, _), Value::Map(entries)) => {
                entries.values().all(|v| admits(item, v))
            }
            _ => false,
        }
    }

    #[test]
    fn every_compiled_in_slot_is_named_on() {
        for (schema, keys) in all() {
            for key in &keys.keys {
                if matches!(key.ty, ValueType::Slot(_)) {
                    assert!(key.name.starts_with("on_"), "{schema}.{}", key.name);
                }
            }
        }
    }

    #[test]
    fn no_trigger_kind_declares_a_reserved_service_key() {
        let reserved = service_reserved();
        for kind in TRIGGER_KINDS {
            for key in &trigger(kind).unwrap().settings.keys {
                assert!(reserved.key(&key.name).is_none(), "{kind}.{}", key.name);
            }
        }
        for key in &claim_common().keys {
            assert!(reserved.key(&key.name).is_none(), "{}", key.name);
        }
    }

    #[test]
    fn every_default_fits_its_key() {
        for (schema, keys) in all() {
            for key in &keys.keys {
                if let Some(default) = &key.default {
                    assert!(
                        admits(&key.ty, default),
                        "{schema}.{} = {default}",
                        key.name
                    );
                }
                assert!(
                    !(key.required && key.default.is_some()),
                    "{schema}.{} is required and defaulted",
                    key.name
                );
                if key.jitter {
                    assert_eq!(key.ty, ValueType::Duration, "{schema}.{}", key.name);
                }
            }
        }
    }

    #[test]
    fn monthly_day_words_are_the_ordinal_weekday_product_and_last() {
        let words = monthly_day_words();
        assert_eq!(words.len(), 49);
        assert!(words.iter().any(|w| w == "last_weekday"));
        assert!(words.iter().any(|w| w == "fifth_sun"));
        assert_eq!(words[0], "last");
    }

    #[test]
    fn agent_effort_sets_follow_the_kind() {
        let effort = |kind: &str| agent(kind).unwrap().key("effort").unwrap().ty.clone();
        assert_eq!(
            effort("claude"),
            ValueType::words(&["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(
            effort("codex"),
            ValueType::words(&["minimal", "low", "medium", "high", "xhigh"])
        );
        assert!(agent("codex").unwrap().key("tools").is_none());
        assert!(agent("kanban").is_none());
        // afkd's common keys come first.
        let claude = agent("claude").unwrap();
        assert_eq!(&claude.names()[..3], ["timeout", "skills", "session"]);
        assert_eq!(
            claude.key("session").unwrap().ty,
            ValueType::words(&["none", "per_claim", "shared"])
        );
    }

    #[test]
    fn each_trigger_kind_passes_its_on_run_what_it_has() {
        let on_run = |kind: &str| {
            let schema = service(&trigger(kind).unwrap());
            match &schema.key("on_run").unwrap().ty {
                ValueType::Slot(sig) => sig.shown(),
                other => panic!("{other:?}"),
            }
        };
        for kind in ["interval", "daily", "hourly", "monthly", "manual"] {
            assert_eq!(on_run(kind), "(run: core.Run)", "{kind}");
        }
        assert_eq!(on_run("fswatch"), "(run: core.Run, changes: list[string])");
        assert_eq!(
            on_run("webhook"),
            "(run: core.Run, request: webhook.Request)"
        );
        let start = service(&trigger("daily").unwrap());
        let ValueType::Slot(sig) = &start.key("on_start").unwrap().ty else {
            panic!("on_start is a slot");
        };
        assert_eq!((sig.timing, sig.shown()), (Timing::Base, "none".into()));
        assert_eq!(sig.head("on_start"), "on_start()");
    }

    #[test]
    fn pre_run_hooks_get_only_the_item_post_run_hooks_the_run_item_and_outcome() {
        let card = || {
            Some(Type::Handle {
                install: "@test/kanban".into(),
                name: "Card".into(),
            })
        };
        let pre = SlotSig::new(Timing::PreRun, hook_params(Timing::PreRun, card()));
        let post = SlotSig::new(Timing::PostRun, hook_params(Timing::PostRun, card()));
        assert_eq!(pre.shown(), "(item: kanban.Card)");
        assert_eq!(hook_params(Timing::PreRun, None), []);
        assert_eq!(
            post.head("on_done"),
            "on_done(run: core.Run, item: kanban.Card, outcome: core.Outcome)"
        );
        assert_eq!(run_params(None), [SlotParam::new("run", Type::Run)]);
    }

    #[test]
    fn a_plugin_kind_gets_afkds_keys_ahead_of_its_own() {
        let manifest = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", ValueType::string()).required(),
                Key::new("poll_interval", ValueType::string()),
            ]),
            claims: true,
            ..KindSchema::default()
        };
        let trigger = plugin_kind(&manifest, false);
        assert!(trigger.claims);
        assert_eq!(
            trigger.settings.names(),
            ["poll_interval", "max_attempts", "board"]
        );
        assert!(trigger.settings.key("poll_interval").unwrap().jitter);
        let worker = plugin_kind(&manifest, true);
        assert!(!worker.claims);
        assert_eq!(
            &worker.settings.names()[..3],
            ["timeout", "skills", "session"]
        );
    }

    #[test]
    fn lists_read_as_prose() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(or_list(&words(&["a"])), "a");
        assert_eq!(or_list(&words(&["a", "b", "c"])), "a, b or c");
        assert!(or_list(&monthly_day_words()).ends_with(", …"));
    }
}
