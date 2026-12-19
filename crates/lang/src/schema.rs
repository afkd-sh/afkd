//! Settings schemas (reference §5.3, §7.2, §8.1, §9.1, §10.2, §11, §13.3, §13.9, §15):
//! what each settings body may hold, and the §16.3 "Settings" checks every body shares. A
//! [`Schema`] lists a body's [`Key`]s; the compiled-in schemas transcribe the spec's
//! tables, and a plugin's come from its manifest through [`Schemas`]. `check_body` holds
//! every rule that does not depend on where a body lives, so a rule has one wording in a
//! definition, the `daemon` block and a plugin config alike; what needs the rest of the
//! program is the checker's.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

use crate::agent::{AgentDecl, Bypass};
use crate::ast::{
    self, Block, Body, Expr, ExprKind, KindForm, Member, Setting, SettingValue, StrPart,
};
use crate::check::{
    env_field, found_nil, is_nil, mismatch_hint, no_member_of, only_optional_holds_nil,
    strip_parens, NEVER_NIL_HINT,
};
use crate::consts::{fallback_failed, load_time_value, Entries, Value};
use crate::diag::{Diagnostic, Span};
use crate::env::{env_name, is_env_name};
use crate::ir;
use crate::model::{MAX_INSTANCES, MAX_QUEUE_CAPACITY};
use crate::package::{leaf, SettingsFile};
use crate::stdlib;
use crate::suggest::{boolean_spelling, nearest, null_word, snippet, NO_NULL};
use crate::triggers::{DAY_CLASS_TOKENS, EVENT_TOKENS, ORDINAL_TOKENS, WEEKDAY_TOKENS};
use crate::types::{with_article, EnumType, Type, INTERPOLATES_HINT};

pub mod wire;

/// The longest `description`, in characters (§12.1).
pub const MAX_DESCRIPTION_LEN: usize = 200;
/// A webhook `secret` shorter than this warns (§13.6).
pub const MIN_SECRET_LEN: usize = 32;
/// The words a service's `instances` takes (§12.5), `n(N)`, `each(LIST)` and
/// `on({"<pattern>": n(N) or each(LIST)})`: the one list every reader of a form, and every
/// message naming one, takes them from.
pub const INSTANCES_FORMS: [&str; 3] = ["n", "each", "on"];

/// The keys one settings body may hold.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schema {
    /// In the order the spec lists them.
    pub keys: Vec<Key>,
}

impl Schema {
    /// A schema of `keys`.
    #[must_use]
    pub fn new(keys: Vec<Key>) -> Self {
        Self { keys }
    }

    /// Key `name`, if the schema has it.
    #[must_use]
    pub fn key(&self, name: &str) -> Option<&Key> {
        self.keys.iter().find(|key| key.name == name)
    }

    /// Every key's name, in order.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.keys.iter().map(|key| key.name.as_str()).collect()
    }

    /// This schema's keys, then those of `other` it does not have: a key of the same
    /// name is this schema's.
    #[must_use]
    pub fn with(mut self, other: &Self) -> Self {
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
    #[must_use]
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
    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// The key, taking a jitter range.
    #[must_use]
    pub fn jitter(mut self) -> Self {
        self.jitter = true;
        self
    }

    /// The key, defaulting to `value`.
    #[must_use]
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
    /// A `str`, with what a path must look like.
    Str(StrRule),
    /// A `duration`.
    Duration,
    /// A `time.Time`, which only a plugin's manifest types (§16.3): unix milliseconds on the
    /// wire.
    Time,
    /// One of these words of afkd's or a plugin's, which no type names (§5.2): bare in a
    /// setting, `keep_runs Always` (§5.3).
    Enum(Vec<String>),
    /// A value of the type, or one of these words, bare: a monthly day token.
    Or(Box<Self>, Vec<String>),
    /// A `list` of the type: a list literal, a bare comma list, a lone item, or a value
    /// that already is a list (§4.3).
    List(Box<Self>),
    /// A `map` of the type, keyed as the rule says.
    Map(Box<Self>, MapKeys),
    /// `nil`, a value that may be `nil`, or a value the first type takes: a struct's
    /// `list[T]?`, `map[K, T]?` or enum `E?` field (§5.3), of the declared type.
    Optional(Box<Self>, Type),
    /// A sandbox's name.
    Sandbox,
    /// A queue's name.
    Queue,
    /// A service's `instances` (§12.5): one of the [`INSTANCES_FORMS`], `n(N)`, `each(LIST)`
    /// or `on({"<pattern>": n(N) or each(LIST), …})`, each count and list known at load.
    Instances,
    /// A code slot: `(params) { statements }`, with its parameters and when it runs.
    Slot(SlotSig),
    /// A value of a struct's field (§5.3), of its written type: a constant, a literal,
    /// `env.get(…)`, a struct constant by name, a struct literal, `nil` for a `T?`.
    Typed(Type),
    /// A struct's `proc(…)` field (§5.3), of the proc type: a proc written in place, checked
    /// as a slot of the signature, or any value of the type, a proc's name, `fn.partial(…)`
    /// or a constant.
    Proc(SlotSig, Type),
    /// A non-empty `str`, or a literally written `nil` that binds unauthenticated (the
    /// daemon's, §17.1).
    Password,
    /// A struct's field whose written type did not read (§18.1), which is already
    /// reported: it takes whatever it is set to, walked for its own consistency only,
    /// and is never missing.
    Unread,
    /// A member of an enum a config, a plugin or a std package declares (§5.2, §16.3, §14.8),
    /// such as `time.Weekday`: in a setting the bare word, or the member in full or a
    /// constant of the enum, `Member` bare in code, its name as a JSON string on the wire.
    DeclaredEnum(Arc<EnumType>),
    /// A value of a struct a plugin declares (§16.3): a literal or a constant of it in code
    /// and in a setting, an object holding every field on the wire.
    PluginStruct(StructType),
    /// A struct a plugin declares, as a stored [`StructField::ty`] names it: by its install and
    /// name, rooted nowhere. A struct may hold itself, so a stored field never owns the struct
    /// it names; [`StructType::field_type`] roots the name against the table it was read from,
    /// as a [`Self::PluginStruct`]. A site's type is never this.
    StructRef {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The struct's name.
        name: String,
    },
}

impl ValueType {
    /// The struct a value of this type is, or holds as its optional value, its list's item or
    /// its map's value, at any depth of those; `None` for a type that holds none.
    #[must_use]
    pub fn held_struct(&self) -> Option<&StructType> {
        match self {
            Self::PluginStruct(of) => Some(of),
            Self::List(item) | Self::Map(item, _) | Self::Optional(item, _) => item.held_struct(),
            _ => None,
        }
    }

    /// Whether this type, as a stored field writes it, names a struct, bare, optional, or as a
    /// list's item or a map's value, at any depth of those.
    #[must_use]
    pub fn names_struct(&self) -> bool {
        match self {
            Self::PluginStruct(_) | Self::StructRef { .. } => true,
            Self::List(item) | Self::Map(item, _) | Self::Optional(item, _) => item.names_struct(),
            _ => false,
        }
    }

    /// A string that may be any text.
    #[must_use]
    pub fn string() -> Self {
        Self::Str(StrRule::Any)
    }

    /// Bare words `words`.
    #[must_use]
    pub fn words(words: &[&str]) -> Self {
        Self::Enum(words.iter().map(ToString::to_string).collect())
    }

    /// A list of `item`.
    #[must_use]
    pub fn list(item: Self) -> Self {
        Self::List(Box::new(item))
    }

    /// The signature of a proc field's code, written in place: the field's, or an optional
    /// proc field's.
    #[must_use]
    pub fn proc_slot(&self) -> Option<&SlotSig> {
        match self {
            Self::Proc(sig, _) => Some(sig),
            Self::Optional(inner, _) => inner.proc_slot(),
            _ => None,
        }
    }

    /// The checked type a value of this key has, for typing it; `None` for what only
    /// afkd's or a plugin's words or a body make.
    #[must_use]
    pub fn ty(&self) -> Option<Type> {
        Some(match self {
            Self::Int { .. } => Type::Int,
            Self::Float => Type::Float,
            Self::Bool => Type::Bool,
            // What a password is written as; the daemon's `nil` is checked apart.
            Self::Str(_) | Self::Password => Type::String,
            Self::Duration => Type::Duration,
            Self::Time => Type::Time,
            Self::Or(base, _) => return base.ty(),
            Self::List(item) => Type::List(Box::new(item.ty().unwrap_or(Type::Unknown))),
            Self::Map(item, keys) => Type::Map(
                Box::new(keys.key_type()),
                Box::new(item.ty().unwrap_or(Type::Unknown)),
            ),
            Self::Optional(_, ty) | Self::Typed(ty) | Self::Proc(_, ty) => ty.clone(),
            Self::Sandbox => Type::Sandbox,
            Self::Queue => Type::Queue,
            Self::Unread => Type::Unknown,
            Self::DeclaredEnum(e) => Type::Enum(Arc::clone(e)),
            Self::PluginStruct(of) => Type::PluginStruct {
                install: of.install().to_owned(),
                name: of.name().to_owned(),
            },
            Self::StructRef { install, name } => Type::PluginStruct {
                install: install.clone(),
                name: name.clone(),
            },
            Self::Enum(_) | Self::Instances | Self::Slot(_) => return None,
        })
    }

    /// The checked type of a plugin's parameter or field of this type (§16.3): [`Self::ty`],
    /// where an enum's words are an enum of its own.
    #[must_use]
    pub fn checked(&self) -> Type {
        match self {
            Self::Enum(words) => Type::Enum(Arc::new(EnumType {
                name: None,
                local: None,
                members: words.clone(),
                carries: false,
            })),
            Self::List(item) => Type::List(Box::new(item.checked())),
            Self::Map(item, keys) => Type::Map(Box::new(keys.key_type()), Box::new(item.checked())),
            Self::Optional(item, _) => Type::optional(item.checked()),
            ty => ty.ty().unwrap_or(Type::Unknown),
        }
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
    /// A memory size such as `"8G"` (§10.1), `0` too where `zero`.
    Size {
        /// Whether `"0"` is a value.
        zero: bool,
    },
    /// A sandbox's `network` entry such as `"github.com:443"` (§10.1).
    NetworkEntry,
    /// An environment variable's name, `[A-Za-z_][A-Za-z0-9_]*` (§10.1).
    EnvName,
}

/// What a map key's keys must be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapKeys {
    /// Any string.
    Any,
    /// Environment variable names, `[A-Za-z_][A-Za-z0-9_]*` (§12.1).
    EnvNames,
    /// The members of an enum whose members carry no values (§5.2): a struct's
    /// `map[Target, T]` field.
    Members(Arc<EnumType>),
}

impl MapKeys {
    /// The keys a map keyed by `key` takes: an enum's members when its members carry no
    /// values, any string for any other key type, `str` or one already reported.
    #[must_use]
    pub fn of(key: &Type) -> Self {
        match key {
            Type::Enum(e) if !e.carries => Self::Members(Arc::clone(e)),
            _ => Self::Any,
        }
    }

    /// The key type of a map keyed so: the enum for its members, else `str`.
    #[must_use]
    pub fn key_type(&self) -> Type {
        match self {
            Self::Any | Self::EnvNames => Type::String,
            Self::Members(e) => Type::Enum(Arc::clone(e)),
        }
    }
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
    /// A struct's proc field (§5.3), run when code calls it.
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
    /// What it returns: only a struct's proc field returns anything (§5.3).
    pub rets: Vec<Type>,
}

impl SlotSig {
    /// A slot run at `timing`, passed `params`, returning nothing.
    #[must_use]
    pub fn new(timing: Timing, params: Vec<SlotParam>) -> Self {
        Self {
            timing,
            params,
            rets: Vec::new(),
        }
    }

    /// `key proc(a, b)`, the slot's head as a hint writes it: each parameter's name, its type
    /// left to the kind (§12.6).
    #[must_use]
    pub fn head(&self, key: &str) -> String {
        format!("{key} {}", self.value())
    }

    /// `proc(a, b)`, the head of the slot's value.
    #[must_use]
    pub fn value(&self) -> String {
        let names: Vec<&str> = self.params.iter().map(|p| p.name.as_str()).collect();
        format!("proc({})", names.join(", "))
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
    #[must_use]
    pub fn new(name: &str, ty: Type) -> Self {
        Self {
            name: name.into(),
            ty,
        }
    }

    /// `name: T`, as a slot writes it.
    #[must_use]
    pub fn shown(&self) -> String {
        format!("{}: {}", self.name, self.ty)
    }
}

/// The parameters of a run slot (§12.6): the run, then the claimed item when the kind
/// claims one.
#[must_use]
pub fn run_params(item: Option<Type>) -> Vec<SlotParam> {
    let mut params = vec![SlotParam::new("run", Type::Run)];
    params.extend(item.map(|ty| SlotParam::new("item", ty)));
    params
}

/// The parameters of a trigger hook run at `timing` (§13.8): only the item before the
/// run, which does not exist yet; a run slot's otherwise, and the outcome after the run.
#[must_use]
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
    /// keys and `session Per_Item` apply.
    pub claims: bool,
    /// A worker's reply fields beyond the core ones, by name: a manifest's.
    pub reply: BTreeMap<String, ValueType>,
    /// What every slot of a trigger kind is passed between the run and the item, each by its
    /// manifest name: the values a plugin hands over in a unit's `args` (§16.3). Empty for a
    /// kind that passes none, and for a worker.
    pub slot_values: Vec<(String, ValueType)>,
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
    /// Its actions, by name: each returns the plugin's `<leaf>.Error?`, or, when it names what
    /// it returns, a `result[T, <leaf>.Error]` of it, `result[<leaf>.<Handle>, <leaf>.Error]` or
    /// `result[list[str], <leaf>.Error]`, and takes each handle it acts on as an argument, in any
    /// parameter (§16.3).
    pub actions: BTreeMap<String, CallSchema>,
    /// What it offers to `with`, by name: each returns an `afkd.Scope` (§15.2).
    pub withables: BTreeMap<String, CallSchema>,
    /// Its handle types, by name (§5.9).
    pub handles: BTreeMap<String, HandleSchema>,
    /// The enums it declares, by name (§16.3): `tracker.Priority`.
    pub enums: BTreeMap<String, Arc<EnumType>>,
    /// The structs it declares, by name (§16.3): `tracker.Workspace`.
    pub structs: StructTable,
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

/// The structs one plugin declares, by name, shared by every [`StructType`] rooted in it: cheap
/// to clone. A stored field names another struct by [`ValueType::StructRef`], so the table
/// holds no cycle however the structs refer to each other.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StructTable {
    /// The plugin's install name, `@scope/name`.
    install: String,
    structs: Arc<BTreeMap<String, StructSchema>>,
}

impl StructTable {
    /// The table of plugin `install`'s `structs`, each by its name.
    #[must_use]
    pub fn new(install: &str, structs: impl IntoIterator<Item = StructSchema>) -> Self {
        let structs = structs
            .into_iter()
            .map(|of| (of.name.clone(), of))
            .collect();
        Self {
            install: install.to_owned(),
            structs: Arc::new(structs),
        }
    }

    /// The plugin's install name, `@scope/name`.
    #[must_use]
    pub fn install(&self) -> &str {
        &self.install
    }

    /// Struct `name`, if the plugin declares it.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&StructSchema> {
        self.structs.get(name)
    }

    /// Whether the plugin declares a struct `name`.
    #[must_use]
    pub fn contains_key(&self, name: &str) -> bool {
        self.structs.contains_key(name)
    }

    /// The structs' names, in name order.
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.structs.keys()
    }

    /// The structs, each with its name, in name order.
    pub fn iter(&self) -> std::collections::btree_map::Iter<'_, String, StructSchema> {
        self.structs.iter()
    }

    /// Whether the plugin declares none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.structs.is_empty()
    }

    /// The type of struct `name`, rooted in this table; `None` where the plugin declares no
    /// such struct.
    #[must_use]
    pub fn struct_type(&self, name: &str) -> Option<StructType> {
        StructType::new(self.clone(), name)
    }
}

impl std::ops::Index<&str> for StructTable {
    type Output = StructSchema;

    fn index(&self, index: &str) -> &StructSchema {
        &self.structs[index]
    }
}

impl<'a> IntoIterator for &'a StructTable {
    type Item = (&'a String, &'a StructSchema);
    type IntoIter = std::collections::btree_map::Iter<'a, String, StructSchema>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// A struct of a plugin, rooted in the plugin's [`StructTable`]: the type of a site that holds
/// one (§16.3). It owns the table, not the struct, so a struct that holds itself is no cycle of
/// owners. A stored field names another struct only by [`ValueType::StructRef`]; walk into a
/// field through [`Self::field_type`], which roots that name in the same table. Two are the same
/// type when they name the same struct of the same plugin, and the `Debug` prints that name.
#[derive(Clone)]
pub struct StructType {
    table: StructTable,
    name: String,
}

impl StructType {
    /// Struct `name` of `table`; `None` where `table` declares no such struct.
    #[must_use]
    pub fn new(table: StructTable, name: &str) -> Option<Self> {
        table.contains_key(name).then(|| Self {
            table,
            name: name.to_owned(),
        })
    }

    /// The struct's declaration, whose stored fields name other structs by
    /// [`ValueType::StructRef`]: read a field's type through [`Self::field_type`].
    #[must_use]
    pub fn schema(&self) -> &StructSchema {
        &self.table.structs[&self.name]
    }

    /// The type's name: `Workspace`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The plugin's install name, `@scope/name`.
    #[must_use]
    pub fn install(&self) -> &str {
        &self.table.install
    }

    /// The identity a value of it carries (§3.6): see [`StructSchema::identity`].
    #[must_use]
    pub fn identity(&self) -> String {
        self.schema().identity()
    }

    /// The type as a config writes it: `tracker.Workspace`.
    #[must_use]
    pub fn shown(&self) -> String {
        self.schema().shown()
    }

    /// Field `name`, as stored, if the struct declares it.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&StructField> {
        self.schema().field(name)
    }

    /// The struct's fields as stored, in declaration order.
    #[must_use]
    pub fn stored_fields(&self) -> &[StructField] {
        &self.schema().fields
    }

    /// What `field`, one of this struct's, holds, its struct names rooted in this struct's table
    /// at any depth of its lists, maps and optionals.
    #[must_use]
    pub fn field_type(&self, field: &StructField) -> ValueType {
        self.rooted(&field.ty)
    }

    /// Each field of the struct in declaration order, with what it holds, as
    /// [`Self::field_type`] gives it.
    pub fn fields(&self) -> impl Iterator<Item = (&StructField, ValueType)> {
        self.stored_fields()
            .iter()
            .map(|field| (field, self.field_type(field)))
    }

    /// The type of field `name`, rooted, if the struct declares it.
    #[must_use]
    pub fn named_field_type(&self, name: &str) -> Option<ValueType> {
        self.field(name).map(|field| self.field_type(field))
    }

    /// A value of this struct built of the fields `written`: see [`StructSchema::filled`].
    #[must_use]
    pub fn filled(&self, written: Entries) -> Option<Value> {
        self.schema().filled(written)
    }

    /// The path of the first field `hit` takes, in declaration order, among this struct's
    /// fields and, below a field that holds a struct, that struct's: `owner.token`. Each
    /// struct is walked once, so a struct that reaches itself ends the walk. `hit` is passed a
    /// field and what it holds.
    #[must_use]
    pub fn find_field(&self, hit: &dyn Fn(&StructField, &ValueType) -> bool) -> Option<String> {
        self.find_field_in(&mut BTreeSet::new(), hit)
    }

    fn find_field_in(
        &self,
        seen: &mut BTreeSet<String>,
        hit: &dyn Fn(&StructField, &ValueType) -> bool,
    ) -> Option<String> {
        if !seen.insert(self.name.clone()) {
            return None;
        }
        for (field, ty) in self.fields() {
            if hit(field, &ty) {
                return Some(field.name.clone());
            }
            let inner = ty
                .held_struct()
                .and_then(|inner| inner.find_field_in(seen, hit));
            if let Some(rest) = inner {
                return Some(format!("{}.{rest}", field.name));
            }
        }
        None
    }

    fn rooted(&self, ty: &ValueType) -> ValueType {
        match ty {
            ValueType::StructRef { name, .. } => Self::new(self.table.clone(), name)
                .map_or_else(|| ty.clone(), ValueType::PluginStruct),
            ValueType::List(item) => ValueType::List(Box::new(self.rooted(item))),
            ValueType::Map(item, keys) => ValueType::Map(Box::new(self.rooted(item)), keys.clone()),
            ValueType::Optional(item, checked) => {
                ValueType::Optional(Box::new(self.rooted(item)), checked.clone())
            }
            other => other.clone(),
        }
    }
}

impl fmt::Debug for StructType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("StructType").field(&self.shown()).finish()
    }
}

impl PartialEq for StructType {
    fn eq(&self, other: &Self) -> bool {
        self.table.install == other.table.install && self.name == other.name
    }
}

impl Eq for StructType {}

/// A struct a plugin declares (§5.8, §16.3): a value code builds with a literal and passes
/// whole, `tracker.Workspace{ api_key: KEY }`, each field a scalar, one of the plugin's enums
/// or structs, its own included, or a list, map or optional of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructSchema {
    /// The plugin's install name, `@scope/name`.
    pub install: String,
    /// The type's name: `Workspace`.
    pub name: String,
    /// Its fields, in declaration order.
    pub fields: Vec<StructField>,
}

/// One field of a [`StructSchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructField {
    /// Its name.
    pub name: String,
    /// What it holds.
    pub ty: ValueType,
    /// What it holds when a literal leaves it out; `None` for one every literal sets.
    pub default: Option<Value>,
    /// Its value is a credential: afkd shows it as `***` in everything a run writes.
    pub secret: bool,
}

impl StructSchema {
    /// The identity a value of it carries (§3.6): `@scope/leaf.Name`, which no package's
    /// identity can be, since a package's name holds no `@`.
    #[must_use]
    pub fn identity(&self) -> String {
        crate::resolve::identity(&self.install, &self.name)
    }

    /// The type as a config writes it: `tracker.Workspace`.
    #[must_use]
    pub fn shown(&self) -> String {
        format!("{}.{}", leaf(&self.install), self.name)
    }

    /// Field `name`, if the struct declares it.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&StructField> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// A value of this struct built of the fields `written`, each one it leaves out its
    /// default; `None` when `written` names a field the struct does not declare or leaves out
    /// one with no default.
    #[must_use]
    pub fn filled(&self, mut written: Entries) -> Option<Value> {
        if written.keys().any(|name| self.field(name).is_none()) {
            return None;
        }
        let mut fields = Entries::new();
        for field in &self.fields {
            let value = written
                .remove(&field.name)
                .or_else(|| field.default.clone())?;
            fields.insert(field.name.clone(), value);
        }
        Some(Value::Struct {
            name: self.identity(),
            fields,
        })
    }
}

/// The one [`EnumType`] of plugin `install`'s enum `name` with `members` (§16.3), named
/// `<leaf>.<Name>` as a config writes it: every type of it is built here, so two compare
/// equal.
#[must_use]
pub fn plugin_enum(install: &str, name: &str, members: Vec<String>) -> Arc<EnumType> {
    Arc::new(EnumType {
        name: Some((install.to_owned(), format!("{}.{name}", leaf(install)))),
        local: None,
        members,
        carries: false,
    })
}

/// The texts a run shows as `***` (§16.3): each value a plugin struct's `secret` field
/// holds. Its `Debug` prints how many it holds, never one of them.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Secrets(BTreeSet<String>);

impl Secrets {
    /// No secrets.
    #[must_use]
    pub const fn new() -> Self {
        Self(BTreeSet::new())
    }

    /// Adds `text`; an empty text is never a secret, since masking it would mask nothing.
    pub fn add(&mut self, text: &str) {
        if !text.is_empty() {
            self.0.insert(text.to_owned());
        }
    }

    /// Whether `text` is one of them.
    #[must_use]
    pub fn contains(&self, text: &str) -> bool {
        self.0.contains(text)
    }

    /// Each text, in byte-wise order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// How many texts it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Extend<String> for Secrets {
    fn extend<I: IntoIterator<Item = String>>(&mut self, iter: I) {
        for text in iter {
            self.add(&text);
        }
    }
}

impl<'a> Extend<&'a str> for Secrets {
    fn extend<I: IntoIterator<Item = &'a str>>(&mut self, iter: I) {
        for text in iter {
            self.add(text);
        }
    }
}

impl FromIterator<String> for Secrets {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        let mut secrets = Self::default();
        secrets.extend(iter);
        secrets
    }
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secrets")
            .field("len", &self.0.len())
            .finish_non_exhaustive()
    }
}

/// Adds to `out` the text of each `secret` field of each plugin struct in `value`, a value
/// known at load, walking its lists, maps and structs; `schemas` says which fields
/// are secret.
pub fn secrets_in(value: &Value, schemas: &dyn Schemas, out: &mut Secrets) {
    match value {
        Value::Struct { name, fields } => {
            if let Some(of) = plugin_struct(schemas, name) {
                for field in of.fields.iter().filter(|field| field.secret) {
                    if let Some(Value::Str(text)) = fields.get(&field.name) {
                        out.add(text);
                    }
                }
            }
            for value in fields.values() {
                secrets_in(value, schemas, out);
            }
        }
        Value::List(items) => {
            for item in items {
                secrets_in(item, schemas, out);
            }
        }
        Value::Map(entries) | Value::Error(entries) => {
            for value in entries.values() {
                secrets_in(value, schemas, out);
            }
        }
        Value::Member { values, .. } => {
            for value in values {
                secrets_in(value, schemas, out);
            }
        }
        Value::Bound(bound) => {
            for value in bound.values.values() {
                secrets_in(value, schemas, out);
            }
        }
        Value::Int(_)
        | Value::Float(_)
        | Value::Bool(_)
        | Value::Str(_)
        | Value::Duration(_)
        | Value::Time { .. }
        | Value::Proc(_)
        | Value::Composed(_)
        | Value::Nil => {}
    }
}

/// The plugin struct whose values carry the identity `identity`, `@scope/leaf.Name`.
fn plugin_struct<'s>(schemas: &'s dyn Schemas, identity: &str) -> Option<&'s StructSchema> {
    let (install, name) = identity.rsplit_once('.')?;
    let of = schemas.plugin(install)?.structs.get(name)?;
    Some(of)
}

/// Adds to `out` the text of each `secret` field `value` holds, a value of `ty`, at any depth:
/// a plugin struct, as a struct or as the map of its fields, its fields that hold structs in
/// turn, or a list or map of them, each of them optional or not.
pub fn typed_secrets(value: &Value, ty: &ValueType, out: &mut Secrets) {
    match (ty, value) {
        (ValueType::Optional(item, _), value) => typed_secrets(value, item, out),
        (ValueType::PluginStruct(of), Value::Struct { fields, .. } | Value::Map(fields)) => {
            for (field, ty) in of.fields() {
                let Some(held) = fields.get(&field.name) else {
                    continue;
                };
                if let (true, Value::Str(text)) = (field.secret, held) {
                    out.add(text);
                }
                typed_secrets(held, &ty, out);
            }
        }
        (ValueType::List(item), Value::List(items)) => {
            for value in items {
                typed_secrets(value, item, out);
            }
        }
        (ValueType::Map(item, _), Value::Map(entries)) => {
            for value in entries.values() {
                typed_secrets(value, item, out);
            }
        }
        _ => {}
    }
}

/// Whether a value of `ty` may hold a plugin struct's `secret` field, at any depth: a struct
/// that holds itself is walked once.
#[must_use]
pub fn holds_secrets(ty: &ValueType) -> bool {
    match ty {
        ValueType::PluginStruct(of) => of.find_field(&|field, _| field.secret).is_some(),
        ValueType::List(item) | ValueType::Map(item, _) | ValueType::Optional(item, _) => {
            holds_secrets(item)
        }
        _ => false,
    }
}

/// The parameters of a plugin's action or withable (§8.1, §16.3), and what an action returns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallSchema {
    /// In declaration order: the positional ones, then the named-only ones.
    pub params: Vec<ParamSchema>,
    /// What an action that names `returns` gives back beside its error: a handle of the
    /// plugin's, optional or a list of one, or a value of any type a parameter takes but `enum`
    /// and `afkd.Run`. `None` for an action that names none, and for every withable.
    pub returns: Option<ParamType>,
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

/// What a plugin action's or withable's parameter takes, or what an action gives back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamType {
    /// A value of the type.
    Value(ValueType),
    /// A handle of the plugin's: a [`Type::Handle`], an optional one, `Issue?`, or a
    /// [`Type::List`] of one as what an action returns.
    Handle(Type),
    /// The run a call is made in, the one its slot was passed: [`Type::Run`], or an optional
    /// one, `afkd.Run?`. Only a parameter takes it.
    Run(Type),
}

impl ParamType {
    /// The checked type of what it takes or gives.
    #[must_use]
    pub fn ty(&self) -> Type {
        match self {
            Self::Value(ty) => ty.ty().unwrap_or(Type::Unknown),
            Self::Handle(ty) | Self::Run(ty) => ty.clone(),
        }
    }
}

/// Where the schemas of installed plugins come from: their proto 2 manifests. The app
/// fills this; the tests fill it with a double.
pub trait Schemas {
    /// The schema of installed plugin `install` (`@scope/name`), if its manifest has one.
    fn plugin(&self, install: &str) -> Option<&PluginSchema>;

    /// Whether skill `name` is provided by an installed plugin (§9.6).
    fn has_skill(&self, name: &str) -> bool;

    /// The IANA zone names a `timezone` setting may name (§13.2), from the host's zone
    /// database; `None` where the host has none — a browser — and then no zone is judged.
    fn time_zones(&self) -> Option<&[String]> {
        None
    }

    /// The agent kinds a load knows (§9.2), each with its `ai` package. Every host
    /// declares its own: lang compiles in none.
    fn agents(&self) -> &'static [AgentDecl];
}

fn str_value(text: &str) -> Value {
    Value::Str(text.into())
}

fn ms(ms: i64) -> Value {
    Value::Duration(ms)
}

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;

/// `queue { … }` (§11.1).
#[must_use]
pub fn queue() -> Schema {
    Schema::new(vec![Key::new(
        "capacity",
        ValueType::Int {
            min: 0,
            max: MAX_QUEUE_CAPACITY as i64,
        },
    )
    .default(Value::Int(1))])
}

/// `jail { … }` (§10.1).
#[must_use]
pub fn sandbox() -> Schema {
    let paths = || ValueType::list(ValueType::Str(StrRule::Absolute));
    Schema::new(vec![
        Key::new(
            "network",
            ValueType::list(ValueType::Str(StrRule::NetworkEntry)),
        )
        .default(Value::List(Vec::new())),
        Key::new("read_only", paths()).default(Value::List(Vec::new())),
        Key::new("read_write", paths()).default(Value::List(Vec::new())),
        Key::new("env", ValueType::list(ValueType::Str(StrRule::EnvName)))
            .default(Value::List(Vec::new())),
        Key::new("memory", ValueType::Str(StrRule::Size { zero: false })),
        Key::new("swap", ValueType::Str(StrRule::Size { zero: true })),
    ])
}

/// The keys every worker kind has, compiled in or a plugin's (§9.1).
#[must_use]
pub fn worker_common() -> Schema {
    Schema::new(vec![
        Key::new("timeout", ValueType::Duration).default(ms(HOUR)),
        Key::new("skills", ValueType::list(ValueType::string())).default(Value::List(Vec::new())),
        Key::new(
            "session",
            ValueType::words(&["Fresh", "Per_Item", "Shared"]),
        )
        .default(str_value("Fresh")),
    ])
}

/// The tool an item of an agent's `allow` or `deny` names when it is a rule, the text
/// before its first `(`: `Bash` of `"Bash(make *)"`; `None` for a tool's bare name (§9.1).
/// What a rule matches is its kind's own grammar, which afkd does not read.
#[must_use]
pub fn rule_tool(item: &str) -> Option<&str> {
    item.split_once('(').map(|(tool, _)| tool)
}

/// The tool item `item` of an agent's `allow` or `deny` gives or takes away: a rule's
/// tool, or the bare name itself (§9.1).
#[must_use]
pub fn item_tool(item: &str) -> &str {
    rule_tool(item).unwrap_or(item)
}

/// The server of the MCP tool a bare item of an agent's `allow` names by its full name,
/// `mcp__<server>__<tool>`: `jira` of `"mcp__jira__create_issue"`, the text between `mcp__`
/// and the next `__`. `None` for a rule, a server's wildcard `mcp__<server>__*`, a bare
/// `mcp__<server>`, `mcp__*` and a name that is not an MCP tool's (§9.1).
#[must_use]
pub fn mcp_tool_server(item: &str) -> Option<&str> {
    if rule_tool(item).is_some() {
        return None;
    }
    let (server, tool) = item.strip_prefix("mcp__")?.split_once("__")?;
    (!tool.is_empty() && tool != "*").then_some(server)
}

/// What a `tools` given a list of strings is refused with, where `~allow` takes the list
/// (§9.1): `~tools` takes procs (§9.8).
pub(crate) const TOOLS_GO_IN_ALLOW: &str = "an agent's own tools go in allow";

/// A refusal of an agent's own tools (§9.1), at item `at` of its `allow` or `deny`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolFault<T> {
    /// The item it is reported at.
    pub at: T,
    /// What is wrong.
    pub message: String,
    /// The fix.
    pub hint: String,
}

/// The refusals of an agent's own tools (§9.1): `allow` and `deny` each item at its place,
/// as far as they are known. A kind that takes no rules, `rules` false, refuses a rule in
/// either list, named `kind` as written; an allow rule under `bypass`, the kind's bypass word
/// when the agent sets it, refuses nothing; an MCP tool's full name in `allow` under `bypass`
/// gives its server's every tool, as the mode ignores `allow`; and a bare name in `deny`
/// takes away a tool `allow` gives. A rule in `deny` takes away a part of a tool, whatever
/// `allow` says. A hint writes a setting as form `form` does.
pub(crate) fn tool_faults<T: Copy, S: AsRef<str>>(
    kind: &str,
    rules: bool,
    allow: &[(T, S)],
    deny: &[(T, S)],
    bypass: Option<&Bypass>,
    form: KindForm,
) -> Vec<ToolFault<T>> {
    let mut faults = Vec::new();
    // The bypass word, and how a hint writes the agent setting it.
    let bypassed = bypass.map(|Bypass { setting, word }| {
        let set = match form {
            KindForm::Call => format!("{setting}={word}"),
            KindForm::Definition => format!("{setting} {word}"),
        };
        (word, set)
    });
    for (list, items) in [("allow", allow), ("deny", deny)] {
        let bypassed = bypassed.as_ref().filter(|_| list == "allow");
        for (at, item) in items {
            let (at, item) = (*at, item.as_ref());
            let Some(tool) = rule_tool(item) else {
                if let (Some((word, set)), Some(server)) = (bypassed, mcp_tool_server(item)) {
                    faults.push(ToolFault {
                        at,
                        message: format!(
                            "under {word} the MCP tool \"{item}\" gives every tool of its server"
                        ),
                        hint: format!("write \"mcp__{server}__*\", or drop {set}"),
                    });
                }
                continue;
            };
            if !rules {
                faults.push(ToolFault {
                    at,
                    message: format!("{kind} takes no rules in {list}"),
                    hint: format!("write the tool's name alone: \"{tool}\""),
                });
            } else if let Some((word, set)) = bypassed {
                faults.push(ToolFault {
                    at,
                    message: format!("under {word} the rule \"{item}\" refuses nothing"),
                    hint: format!(
                        "drop {set}, write \"{tool}\" alone, or put what is refused in deny"
                    ),
                });
            }
        }
    }
    for (at, item) in deny {
        let (at, item) = (*at, item.as_ref());
        if rule_tool(item).is_some() {
            continue;
        }
        let given: Vec<String> = allow
            .iter()
            .map(|(_, given)| given.as_ref())
            .filter(|given| item_tool(given) == item)
            .map(|given| format!("\"{given}\""))
            .collect();
        if given.is_empty() {
            continue;
        }
        let given: Vec<&str> = given.iter().map(String::as_str).collect();
        faults.push(ToolFault {
            at,
            message: format!("deny takes away {item}, which allow gives"),
            hint: format!("drop {} from allow", crate::resolve::and_list(&given)),
        });
    }
    faults
}

/// The keys every service has, whatever its trigger kind (§12.1): `on_run` passed
/// nothing, as [`service`] fills it from the kind.
#[must_use]
pub fn service_reserved() -> Schema {
    let slot = |timing| ValueType::Slot(SlotSig::new(timing, Vec::new()));
    Schema::new(vec![
        Key::new("on_run", slot(Timing::Run)).required(),
        Key::new("on_start", slot(Timing::Base)),
        Key::new("on_stop", slot(Timing::Base)),
        Key::new("work_dir", ValueType::Str(StrRule::Absolute)),
        Key::new("jail", ValueType::Sandbox),
        Key::new("queue", ValueType::Queue),
        Key::new(
            "env",
            ValueType::Map(Box::new(ValueType::string()), MapKeys::EnvNames),
        )
        .default(Value::Map(Entries::new())),
        Key::new("autostart", ValueType::Bool).default(Value::Bool(true)),
        Key::new("keep_runs", ValueType::words(&["Always", "On_Fail"]))
            .default(str_value("On_Fail")),
        Key::new("stop_on_fail", ValueType::Bool).default(Value::Bool(false)),
        Key::new("instances", ValueType::Instances),
        Key::new("description", ValueType::string()),
    ])
}

/// The hooks every service has besides the reserved keys, after the kind's own: `on_fail`,
/// run once after each run that faults and passed the run and its outcome (§10.3). A
/// kind that declares its own `on_fail`, as a tracker does with the item too, keeps it,
/// because [`Schema::with`] keeps the first key of a name.
#[must_use]
pub fn service_hooks() -> Schema {
    let post_run = SlotSig::new(Timing::PostRun, hook_params(Timing::PostRun, None));
    Schema::new(vec![Key::new("on_fail", ValueType::Slot(post_run))])
}

/// `service(kind) { … }` for trigger `kind` (§12.1, §12.6): the reserved keys, `on_run`
/// passed what the kind passes, then the kind's own keys and hooks, then the hooks every
/// service has that the kind does not declare.
#[must_use]
pub fn service(kind: &KindSchema) -> Schema {
    let mut schema = service_reserved();
    for key in &mut schema.keys {
        if let ValueType::Slot(sig) = &mut key.ty {
            if sig.timing == Timing::Run {
                sig.params.clone_from(&kind.on_run);
            }
        }
    }
    schema.with(&kind.settings).with(&service_hooks())
}

/// The compiled-in trigger kinds (§13).
pub const TRIGGER_KINDS: [&str; 7] = [
    "interval", "daily", "hourly", "monthly", "fswatch", "webhook", "manual",
];

/// The day tokens of a `monthly` trigger besides ints (§13.4): `Last`, and every
/// `<ordinal>_<weekday>`.
#[must_use]
pub fn monthly_day_words() -> Vec<String> {
    let mut words = vec!["Last".to_owned()];
    for ordinal in ORDINAL_TOKENS {
        for day in WEEKDAY_TOKENS.iter().chain(DAY_CLASS_TOKENS) {
            words.push(format!("{ordinal}_{day}"));
        }
    }
    words
}

/// Compiled-in trigger `kind`'s schema (§13.1-§13.7), with its `on_run`'s parameters
/// (§12.6). None of them claims.
#[must_use]
pub fn trigger(kind: &str) -> Option<KindSchema> {
    let strings = || ValueType::list(ValueType::string());
    let weekdays = || ValueType::list(ValueType::DeclaredEnum(Arc::new(EnumType::weekday())));
    let day = || Key::new("day", weekdays());
    let timezone = || Key::new("timezone", ValueType::string());
    let run_missed = || Key::new("run_missed", ValueType::Bool).default(Value::Bool(false));
    let at = || Key::new("at", strings()).required();
    let keys = match kind {
        "interval" => vec![
            Key::new("every", ValueType::Duration).jitter().required(),
            run_missed(),
        ],
        "daily" => vec![at(), day(), timezone(), run_missed()],
        "hourly" => vec![
            at(),
            Key::new("between", strings()),
            day(),
            timezone(),
            run_missed(),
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
            run_missed(),
        ],
        "fswatch" => vec![
            Key::new("paths", ValueType::list(ValueType::Str(StrRule::Relative))).required(),
            Key::new("events", ValueType::list(ValueType::words(EVENT_TOKENS))),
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
        slot_values: Vec::new(),
    })
}

/// The keys afkd reads from every claim-bearing trigger kind (§13.8).
#[must_use]
pub fn claim_common() -> Schema {
    Schema::new(vec![
        Key::new("every", ValueType::Duration)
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
#[must_use]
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
        slot_values: kind.slot_values.clone(),
    }
}

/// The `daemon { … }` block (§17.1).
#[must_use]
pub fn daemon() -> Schema {
    Schema::new(vec![
        Key::new("runs_dir", ValueType::Str(StrRule::Absolute)),
        Key::new("listen", ValueType::string()),
        Key::new("password", ValueType::Password),
    ])
}

/// What [`check_body`] needs from where the body lives: how to type, evaluate and
/// resolve its values, and where its diagnostics go.
pub(crate) trait SettingsCx<'a> {
    /// `expr`'s type, `expected` giving an empty literal and `nil` their type. What is wrong
    /// inside `expr` is reported here, a `nil` where no `T?` is expected included; any other
    /// mismatch with `expected` is the caller's.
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
    /// Whether `expr`, the value of code slot `key`, names a proc, which is then the slot's
    /// code: whatever is wrong with that proc there is reported.
    fn named(&mut self, key: &Key, sig: &SlotSig, expr: &'a Expr) -> bool;
    /// Types a value whose key is unknown or misshapen, for its own consistency only.
    fn untyped(&mut self, value: &'a SettingValue);
    /// Checks the arguments of `queue lane(args)`, the call at `span` (§9.2), as the place the
    /// service takes on the lane; the lane itself is checked as a bare one is. By default
    /// each argument is typed for its own consistency only.
    fn place(&mut self, lane: &'a Expr, args: &'a [ast::Arg], span: Span) {
        let _ = (lane, span);
        for arg in args {
            self.ty(&arg.value, None);
        }
    }
    /// What becomes of `setting`, whose key the body's schema has not: by default the
    /// unknown-setting error.
    fn unknown_setting(&mut self, setting: &'a Setting) -> UnknownSetting {
        let _ = setting;
        UnknownSetting::Error {
            note: None,
            hint: None,
        }
    }
    /// `(path:line)` for `span`.
    fn at(&self, span: Span) -> String;
    /// The source text `span` covers.
    fn text(&self, span: Span) -> String;
    fn push(&mut self, diagnostic: Diagnostic);
}

/// What [`SettingsCx::unknown_setting`] makes of a setting whose key a body's schema has
/// not.
pub(crate) enum UnknownSetting {
    /// Reported, its value typed, where the schema could not: an agent's `tools` of procs
    /// (§9.8).
    Reported,
    /// The unknown-setting error, with `note` and with `hint` in place of the keys it names.
    Error {
        note: Option<String>,
        hint: Option<String>,
    },
}

/// Where a body is, for the messages [`check_body`] writes.
pub(crate) struct BodySite {
    /// How a message names the body: `service(daily)`, `jail`, `daemon`.
    pub(crate) what: String,
    /// Where a missing required key is reported.
    pub(crate) span: Span,
}

/// Checks `body` against `schema`: every rule of a setting that holds wherever the body
/// lives. Returns each set key's first setting, by name.
pub(crate) fn check_body<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    body: &'a Body,
    schema: &Schema,
    site: &BodySite,
) -> HashMap<&'a str, &'a Setting> {
    let mut seen: HashMap<&'a str, &'a Setting> = HashMap::new();
    let names = schema.names();
    // The keys a misspelt one is nearest to, which it stands for.
    let mut misspelt: Vec<&str> = Vec::new();
    for setting in &body.settings {
        let name = setting.key.name.as_str();
        let Some(key) = schema.key(name) else {
            let UnknownSetting::Error { note, hint } = cx.unknown_setting(setting) else {
                continue;
            };
            misspelt.extend(stands_for(name, &names));
            unknown_key(cx, setting, schema, site, note, hint);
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
            ValueType::Slot(sig) | ValueType::Proc(sig, _) => {
                format!("add {} {{ … }}", sig.head(name))
            }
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

/// An unknown key name and the key its error points at in its place: a claim-bearing kind
/// waits between checks with `every`, as `interval` does (§13.8), so `poll_interval` is
/// pointed at `every`.
const RENAMED_KEYS: [(&str, &str); 1] = [("poll_interval", "every")];

/// The key of `names` an unknown `name` stands for: the one [`RENAMED_KEYS`] pairs it with,
/// when the schema has it, else the nearest spelling.
fn stands_for<'n>(name: &str, names: &[&'n str]) -> Option<&'n str> {
    names
        .iter()
        .copied()
        .find(|key| RENAMED_KEYS.contains(&(name, *key)))
        .or_else(|| nearest(name, names))
}

/// The unknown-setting error at `setting`, with `note`, and with `hint` or else the key of
/// `schema` it stands for or every key.
fn unknown_key<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    setting: &'a Setting,
    schema: &Schema,
    site: &BodySite,
    note: Option<String>,
    hint: Option<String>,
) {
    let name = setting.key.name.as_str();
    let mut diag = Diagnostic::error(
        setting.key.span,
        format!("unknown setting \"{name}\" for {}", site.what),
    );
    if let Some(note) = note {
        diag = diag.note(note);
    }
    let names = schema.names();
    diag = if let Some(hint) = hint {
        diag.hint(hint)
    } else if let Some(near) = stands_for(name, &names) {
        diag.hint(format!("did you mean \"{near}\"?"))
    } else {
        let names: Vec<String> = names.iter().map(ToString::to_string).collect();
        diag.hint(format!("its settings are {}", or_list(&names)))
    };
    cx.push(diag);
}

/// One setting of a known key: its shape, then its value.
fn check_setting<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, setting: &'a Setting) {
    let name = key.name.as_str();
    // A proc written in place, on a proc field or an optional one, is the slot's code.
    if let (Some(sig), SettingValue::Slot(slot)) = (key.ty.proc_slot(), &setting.value) {
        cx.code(key, sig, Some(slot), &slot.body);
        return;
    }
    match (&key.ty, &setting.value) {
        // Its type's own error explains whatever it is set to.
        (ValueType::Unread, value) => cx.untyped(value),
        (ValueType::Proc(_, ty), SettingValue::Expr(expr)) => {
            check_value(cx, key, expr, &ValueType::Typed(ty.clone()), &key.name);
        }
        (ValueType::Slot(sig), SettingValue::Slot(slot)) => {
            cx.code(key, sig, Some(slot), &slot.body);
        }
        (ValueType::Slot(sig) | ValueType::Proc(sig, _), SettingValue::Block(block)) => {
            cx.push(
                Diagnostic::error(
                    setting.key.span,
                    format!("slot \"{name}\" needs proc and its parameters"),
                )
                .hint(format!("write {} {{ … }}", sig.head(name))),
            );
            cx.code(key, sig, None, block);
        }
        (ValueType::Slot(sig), SettingValue::Expr(expr)) if cx.named(key, sig, expr) => {}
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
                    Span::new(slot.span.start, slot.params_span.end),
                    format!("\"{name}\" is not a code slot: only a slot takes a proc"),
                )
                .hint(format!("drop the proc and its parameters: {name} …")),
            );
            cx.untyped(value);
        }
        (ValueType::Map(..), SettingValue::Block(block)) if block.stmts.is_empty() => {}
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
        // A lane and the place taken on it, `queue heavy(priority=High)` (§9.2).
        (
            ValueType::Queue,
            SettingValue::Expr(Expr {
                kind: ExprKind::Call { callee, args },
                span,
                ..
            }),
        ) => {
            check_value(cx, key, callee, &key.ty, &key.name);
            cx.place(callee, args, *span);
        }
        (ValueType::Instances, SettingValue::Expr(expr)) => instances(cx, key, expr),
        (ty, SettingValue::Expr(expr)) => check_value(cx, key, expr, ty, &key.name),
    }
}

/// A service's `instances` value (§12.5): one of the [`INSTANCES_FORMS`], each count an int
/// of 1 to [`MAX_INSTANCES`] and each list a `list[str]` of 1 to [`MAX_INSTANCES`] strings.
fn instances<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, expr: &'a Expr) {
    match instances_form(expr) {
        Some(InstancesForm::N(count)) => instances_count(cx, key, count),
        Some(InstancesForm::Each(list)) => instances_list(cx, key, list),
        Some(InstancesForm::On(entries)) => {
            if entries.is_empty() {
                cx.push(Diagnostic::error(
                    expr.span,
                    "on names at least one machine pattern",
                ));
            }
            for entry in entries {
                if entry.key.name.is_empty() {
                    cx.push(Diagnostic::error(
                        entry.key.span,
                        "a machine pattern is not empty",
                    ));
                }
                match on_entry(&entry.value) {
                    Some(InstancesForm::N(count)) => instances_count(cx, key, count),
                    Some(InstancesForm::Each(list)) => instances_list(cx, key, list),
                    _ => not_an_entry(cx, &entry.value),
                }
            }
        }
        None => not_instances(cx, expr),
    }
}

/// The count of an `n(N)` pool, `count`, an int of 1 to [`MAX_INSTANCES`] known at load.
fn instances_count<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, count: &'a Expr) {
    let found = cx.ty(count, Some(&Type::Int));
    if !found.fits(&Type::Int) {
        cx.mismatch(count, key, &Type::Int, &found);
        return;
    }
    // A count that does not read, such as one past the load's read bound, is reported there.
    match cx.value(count) {
        Some(Value::Int(n)) if !(1..=MAX_INSTANCES as i64).contains(&n) => {
            cx.push(Diagnostic::error(
                count.span,
                format!(
                    "{} takes 1 to {MAX_INSTANCES} copies, not {n}",
                    INSTANCES_FORMS[0]
                ),
            ));
        }
        _ => {}
    }
}

/// The list of an `each(list)`, a `list[str]` of 1 to [`MAX_INSTANCES`] strings known at
/// load.
fn instances_list<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, list: &'a Expr) {
    let expected = Type::List(Box::new(Type::String));
    // Typed as written, so a list of ints is one mismatch and not an error per element.
    let found = cx.ty(list, None);
    if !found.fits(&expected) {
        cx.mismatch(list, key, &expected, &found);
        return;
    }
    // A list that does not read, such as one past the load's read bound, is reported there.
    match cx.value(list) {
        Some(Value::List(items)) if !(1..=MAX_INSTANCES).contains(&items.len()) => {
            cx.push(Diagnostic::error(
                list.span,
                format!(
                    "{} takes 1 to {MAX_INSTANCES} copies, not {}",
                    INSTANCES_FORMS[1],
                    items.len()
                ),
            ));
        }
        _ => {}
    }
}

/// The value of an `on` entry that is not `n(N)` or `each(LIST)`: one written with other
/// arguments than its one, or any other value.
fn not_an_entry<'a, C: SettingsCx<'a>>(cx: &mut C, value: &'a Expr) {
    let [n, each, on] = INSTANCES_FORMS;
    let message = match &value.kind {
        ExprKind::Call { callee, args } if written_word(callee) == Some(n) => {
            for arg in args {
                cx.ty(&arg.value, None);
            }
            format!("{n} takes one int, the count of copies")
        }
        ExprKind::Call { callee, args } if written_word(callee) == Some(each) => {
            for arg in args {
                cx.ty(&arg.value, None);
            }
            format!("{each} takes one list[str], a string per copy")
        }
        _ => {
            if written_word(value).is_none() {
                cx.ty(value, None);
            }
            format!("{on} takes a map from a machine pattern to {n}(N) or {each}(LIST)")
        }
    };
    cx.push(Diagnostic::error(value.span, message));
}

/// An `instances` value that [`instances_form`] does not read: a form written with other
/// arguments than the ones it takes, or a value written in none of the forms.
fn not_instances<'a, C: SettingsCx<'a>>(cx: &mut C, expr: &'a Expr) {
    let [n, each, on] = INSTANCES_FORMS;
    let ExprKind::Call { callee, args } = &expr.kind else {
        if written_word(expr).is_none() {
            cx.ty(expr, None);
        }
        not_a_form(cx, expr);
        return;
    };
    for arg in args {
        cx.ty(&arg.value, None);
    }
    match written_word(callee) {
        Some(form) if form == n => {
            cx.push(Diagnostic::error(
                expr.span,
                format!("{form} takes one int, the count of copies"),
            ));
        }
        Some(form) if form == each => {
            cx.push(Diagnostic::error(
                expr.span,
                format!("{form} takes one list[str], a string per copy"),
            ));
        }
        Some(form) if form == on => {
            cx.push(Diagnostic::error(
                expr.span,
                format!("{form} takes a map from a machine pattern to {n}(N) or {each}(LIST)"),
            ));
        }
        _ => not_a_form(cx, expr),
    }
}

/// An `instances` value written in none of the [`INSTANCES_FORMS`]; a lone count is pointed at
/// the form that takes one.
fn not_a_form<'a, C: SettingsCx<'a>>(cx: &mut C, expr: &'a Expr) {
    let [n, each, on] = INSTANCES_FORMS;
    let diag = Diagnostic::error(
        expr.span,
        format!("instances takes {n}(N), {each}(LIST) or {on}({{\"<pattern>\": {n}(N), ...}})"),
    );
    cx.push(if matches!(expr.kind, ExprKind::Int(_)) {
        diag.hint(format!("write {n}(N) for a pool of up to N copies"))
    } else {
        diag
    });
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

/// `expr`, a setting's value or an item or entry of one, against `ty`. A word is written
/// bare; any other value of a declared enum, the member in
/// full or a constant, is typed as code types it (§5.2, §5.3). A hint writes `write` ahead
/// of a word: the key for a whole value or a list item, and the entry's `key:` for a map
/// entry.
fn check_value<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    ty: &ValueType,
    write: &str,
) {
    let name = key.name.as_str();
    match ty {
        ValueType::Enum(words) => {
            if !word_spelling(cx, name, expr, words, write) {
                not_a_word(cx, name, expr, words);
            }
        }
        ValueType::DeclaredEnum(e) => {
            if !word_spelling(cx, name, expr, &e.members, write) {
                scalar(cx, key, expr, ty, &[]);
            }
        }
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
                    let name = &entry.key.name;
                    match keys {
                        MapKeys::EnvNames if !is_env_name(name) => {
                            let hint = format!("write {}", env_name(name));
                            cx.push(not_an_env_name(entry.key.span, name, hint));
                        }
                        MapKeys::Members(e) if !e.has(name) => {
                            let span = entry.key.span;
                            cx.push(no_member_of(span, &keys.key_type(), e, name, ""));
                        }
                        _ => {}
                    }
                    let entry_key = format!("{}:", cx.text(entry.key.span));
                    check_value(cx, key, &entry.value, item, &entry_key);
                }
            }
            _ => scalar(cx, key, expr, ty, &[]),
        },
        // Ahead of a list of words, which would take `nil` for an item.
        ValueType::Optional(..) if is_nil(expr) => {
            cx.ty(expr, ty.ty().as_ref());
        }
        ValueType::Optional(inner, _) => match (&**inner, &expr.kind) {
            (ValueType::List(item), kind) if !matches!(kind, ExprKind::List(_)) => {
                list_value(cx, key, expr, item, true);
            }
            (ValueType::Map(..), kind) if !matches!(kind, ExprKind::Map(_)) => {
                scalar(cx, key, expr, ty, &[]);
            }
            (ValueType::DeclaredEnum(e), _) => {
                if !word_spelling(cx, name, expr, &e.members, write) {
                    optional_scalar(cx, key, expr, inner);
                }
            }
            // Words, and a list or map literal item by item.
            (
                ValueType::Enum(_) | ValueType::Or(..) | ValueType::List(_) | ValueType::Map(..),
                _,
            ) => {
                check_value(cx, key, expr, inner, write);
            }
            _ => optional_scalar(cx, key, expr, inner),
        },
        ValueType::Password => password(cx, key, expr),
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
    // A list of afkd's or a plugin's words holds nothing else, so a lone value is an item.
    // A declared enum's word is an item too, and any other value is typed below, as the list
    // or as an item; a lone `nil` is the list's value, not an item's, as for any `list[T?]`.
    let settled = match item {
        ValueType::Enum(_) => {
            check_value(cx, key, expr, item, &key.name);
            true
        }
        ValueType::DeclaredEnum(e) => word_spelling(cx, &key.name, expr, &e.members, &key.name),
        ValueType::Optional(inner, _) if !is_nil(expr) => match &**inner {
            ValueType::DeclaredEnum(e) => word_spelling(cx, &key.name, expr, &e.members, &key.name),
            _ => false,
        },
        ValueType::Or(base, words) => or_word(cx, &key.name, expr, base, words, &key.name),
        _ => false,
    };
    if settled {
        return;
    }
    if let ExprKind::Name(word) = &expr.kind {
        // A member of the enum the item is, which the checker takes before any other name of
        // that spelling (§5.2).
        let member = item.ty().is_some_and(|ty| is_member_of(&ty, word));
        if !member && !cx.resolves(word, expr.span) {
            if key.name == "network" {
                network_word(cx, word, expr.span);
            } else {
                unknown_word(cx, word, expr.span, item);
            }
            return;
        }
        if !member && cx.std_package(word, expr.span) {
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

/// The word spellings of a value of setting `key`, which takes a `base` value or one of
/// `words` bare, before it is typed: whether one settled it, valid or reported.
fn or_word<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &str,
    expr: &'a Expr,
    base: &ValueType,
    words: &[String],
    write: &str,
) -> bool {
    let takes = || {
        let base = base.ty().map_or_else(String::new, |ty| format!("{ty} or "));
        format!("{key} takes {base}{}", or_list(words))
    };
    known_word(cx, key, expr, words, takes, write)
        || (base.ty() != Some(Type::String) && quoted_word(cx, expr, words))
}

/// A value of a key or item that takes no words (beyond `words`), or that is no word of a
/// declared enum: typed against `ty`, then judged by its value.
fn scalar<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    ty: &ValueType,
    words: &[String],
) {
    typed_scalar(cx, key, expr, ty, words, false);
}

/// A value of an optional key that is neither `nil` nor one of its words: judged as a value
/// of `inner`, the type it holds, with that type's hints, where a value that may be `nil`,
/// such as a constant of `str?`, fits too (§5.7).
fn optional_scalar<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    inner: &ValueType,
) {
    typed_scalar(cx, key, expr, inner, &[], true);
}

/// [`scalar`], where a value of `ty`'s optional fits too when `or_nil`.
fn typed_scalar<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &Key,
    expr: &'a Expr,
    ty: &ValueType,
    words: &[String],
    or_nil: bool,
) {
    if let ExprKind::Name(word) = &expr.kind {
        // A member of the enum the key takes, which the checker takes before any other name of
        // that spelling (§5.2).
        let member = ty.ty().is_some_and(|ty| is_member_of(&ty, word));
        if !member && !cx.resolves(word, expr.span) {
            unknown_word(cx, word, expr.span, ty);
            return;
        }
        if !member && cx.std_package(word, expr.span) {
            return;
        }
    }
    let want = ty.ty().unwrap_or(Type::Unknown);
    let found = cx.ty(expr, Some(&want));
    let fits = found.fits(&want) || (or_nil && found.fits(&Type::optional(want.clone())));
    if !fits {
        cx.mismatch(expr, key, &want, &found);
        return;
    }
    if let Some(value) = cx.value(expr) {
        value_rules(cx, key, expr.span, &value, ty, words);
    }
}

/// Whether `word` is a member of `ty`, an enum or its optional (§5.2).
fn is_member_of(ty: &Type, word: &str) -> bool {
    matches!(ty.non_nil(), Type::Enum(e) if e.has(word))
}

const NIL_NOTE: &str = "only password nil, written as the value, binds unauthenticated, so no environment variable can open the endpoint";
/// The word each key takes for "nothing", where a written `none` is pointed: an absent
/// value is spelled `nil` (§5.7), so no setting takes `none`.
const NONE_WORDS: [(&str, &str); 1] = [("session", "Fresh")];

/// The bare words a sandbox's `network` refuses (§10.1), each paired with the list form its
/// hint writes. A bare word there is one of these far more often than a constant's
/// misspelling.
const OLD_NETWORK_WORDS: [(&str, &str); 4] = [
    ("off", "nothing to reach is written network []"),
    ("none", "nothing to reach is written network []"),
    (
        "loopback",
        "list the localhost ports it uses, as network [ \"localhost:8080\" ]",
    ),
    (
        "host",
        "list the names and ports it reaches, as network [ \"github.com:443\" ]",
    ),
];

/// A `password`'s value (§17.1): a non-empty string, or `nil` written as the value. A bare
/// `none` is an error whose hint writes `nil`. A `str?` types, so its value, not its type,
/// says whether it is `nil`.
fn password<'a, C: SettingsCx<'a>>(cx: &mut C, key: &Key, expr: &'a Expr) {
    if let ExprKind::Name(word) = &expr.kind {
        if !cx.resolves(word, expr.span) {
            if word == "none" {
                cx.push(
                    Diagnostic::error(expr.span, "password takes a str or nil, not none")
                        .note("password nil binds the TCP endpoint unauthenticated, and a quoted \"none\" is a literal password")
                        .hint("write nil"),
                );
            } else {
                unknown_word(cx, word, expr.span, &ValueType::string());
            }
            return;
        }
        if cx.std_package(word, expr.span) {
            return;
        }
    }
    if is_nil(expr) {
        return;
    }
    if let Some(nil) = written_nil(expr) {
        cx.push(
            Diagnostic::error(nil.span, "a computed password cannot be nil")
                .note(NIL_NOTE)
                .hint(
                    "set the variable the password reads and drop the ?? nil, or write \
                     password nil to bind unauthenticated",
                ),
        );
        operands(cx, expr);
        return;
    }
    let typed = Type::optional(Type::String);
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
                    "password is nil at load".to_owned(),
                    "a password".to_owned(),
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
                None => "password is empty".to_owned(),
            };
            cx.push(
                Diagnostic::error(expr.span, message)
                    .hint("set a non-empty password, or password nil to bind unauthenticated"),
            );
        }
        _ => {}
    }
}

/// The `nil` written inside password `expr`, through parentheses and either side of
/// `??`: the one way a load-time `str?` takes it in.
fn written_nil(expr: &Expr) -> Option<&Expr> {
    match &expr.kind {
        ExprKind::Nil => Some(expr),
        ExprKind::Paren(inner) | ExprKind::Ask(inner) => written_nil(inner),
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
        ExprKind::Paren(inner) | ExprKind::Ask(inner) => operands(cx, inner),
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
pub(crate) fn value_rules<'a, C: SettingsCx<'a>>(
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
            StrRule::Size { zero } => match crate::parse_size(text) {
                None => cx.push(
                    Diagnostic::error(
                        span,
                        format!("{name} takes a size such as \"8G\", not \"{text}\""),
                    )
                    .hint("write a whole number and one of K, M, G or T, counted in 1024s"),
                ),
                Some(0) if !zero => cx.push(
                    Diagnostic::error(span, format!("{name} must be more than 0")).hint(
                        "a step with no memory cannot start; leave memory out for the default",
                    ),
                ),
                Some(_) => {}
            },
            StrRule::NetworkEntry => {
                if let Err(err) = crate::parse_network_entry(text) {
                    let diag = Diagnostic::error(
                        span,
                        format!("\"{text}\" is not a network entry: {}", err.problem),
                    );
                    cx.push(match err.hint {
                        Some(hint) => diag.hint(hint),
                        None => diag,
                    });
                }
            }
            StrRule::EnvName if !is_env_name(text) => {
                cx.push(not_an_env_name(span, text, listed_env_name(text)));
            }
            StrRule::Any | StrRule::Absolute | StrRule::Relative | StrRule::EnvName => {}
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

/// The hint under a mismatch where a value of `want` goes, when `want` is a declared enum of
/// plain members and the two types call for no hint of their own: the members, which a
/// setting writes bare (§5.2). An enum with a member that carries values gets
/// [`carrying_hint`]'s, so it gets none.
pub(crate) fn members_hint(want: &Type) -> Option<String> {
    match want {
        Type::Enum(e) if !e.carries => Some(format!("write one of {}", or_list(&e.members))),
        _ => None,
    }
}

/// The hint under a mismatch where a string `expr` stands for a value of `want`, an enum whose
/// members carry values (or its optional): a setting takes such a member bare, as code does,
/// `Queued` or `Running(2)`, so the hint writes the member for a string that names one, and
/// otherwise lists the members, each with a `…` for each value it carries, `places` of it.
/// `None` for any other pair of types (§5.3).
pub(crate) fn carrying_hint(
    expr: &Expr,
    want: &Type,
    found: &Type,
    places: &dyn Fn(&EnumType, &str) -> usize,
) -> Option<String> {
    let Type::Enum(e) = want.non_nil() else {
        return None;
    };
    if !e.carries || !matches!(found.non_nil(), Type::String) {
        return None;
    }
    let written = |member: &str| match places(e, member) {
        0 => member.to_owned(),
        n => format!("{member}({})", vec!["…"; n].join(", ")),
    };
    if let ExprKind::Str(lit) = &strip_parens(expr).kind {
        if let Some(text) = lit.plain().filter(|text| e.has(text)) {
            return Some(format!("write {}", written(&text)));
        }
    }
    let all: Vec<String> = e.members.iter().map(|m| written(m)).collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    Some(format!(
        "its members are {}",
        crate::resolve::and_list(&all)
    ))
}

/// The word `expr` spells where a setting takes words (§5.2, §5.3): a bare name.
pub(crate) fn written_word(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Name(word) => Some(word),
        _ => None,
    }
}

/// The form a service's `instances` value is written in (§12.5), with what it is written
/// with.
pub(crate) enum InstancesForm<'e> {
    /// `n(count)`.
    N(&'e Expr),
    /// `each(list)`.
    Each(&'e Expr),
    /// `on({"<pattern>": n(count) or each(list), …})`: its entries, in the order written.
    On(&'e [ast::MapEntry]),
}

/// The form `expr`, an `instances` value, is written in: one of the [`INSTANCES_FORMS`],
/// `n(3)` or `on({…})`, called with one positional argument, an int, a list or a map literal.
/// Any other value is `None`.
pub(crate) fn instances_form(expr: &Expr) -> Option<InstancesForm<'_>> {
    let [n, each, on] = INSTANCES_FORMS;
    let ExprKind::Call { callee, args } = &expr.kind else {
        return None;
    };
    let [ast::Arg {
        name: None, value, ..
    }] = args.as_slice()
    else {
        return None;
    };
    match (written_word(callee)?, &value.kind) {
        (word, _) if word == n => Some(InstancesForm::N(value)),
        (word, _) if word == each => Some(InstancesForm::Each(value)),
        (word, ExprKind::Map(entries)) if word == on => Some(InstancesForm::On(entries)),
        _ => None,
    }
}

/// The copies of `expr`, written `n(count)` or `each(list)`, or `None` for any other value:
/// what each entry of an `on` map holds. Only `n` and `each` are entries,
/// so the form is `N` or `Each` and never `On`.
pub(crate) fn on_entry(expr: &Expr) -> Option<InstancesForm<'_>> {
    match instances_form(expr)? {
        form @ (InstancesForm::N(_) | InstancesForm::Each(_)) => Some(form),
        InstancesForm::On(_) => None,
    }
}

/// The word `expr` is, a setting's value or an item of one, where a key or item of type
/// `ty` takes words (§5.2, §17.1): one of them, bare. Any other value, a constant's
/// name included, is `None`.
pub(crate) fn setting_word<'e>(ty: &ValueType, expr: &'e Expr) -> Option<&'e str> {
    let words = match ty {
        ValueType::Enum(words) | ValueType::Or(_, words) => words,
        ValueType::DeclaredEnum(e) => &e.members,
        _ => return None,
    };
    written_word(expr).filter(|word| words.iter().any(|w| w == word))
}

/// `value`, a setting folded at load, as a key of type `ty` takes it (§5.2, §9.2): an enum
/// member is its word, and a list of them a list of words.
pub(crate) fn shaped(ty: &ValueType, value: Value) -> ir::SettingValue {
    match (ty, value) {
        (ValueType::Enum(_) | ValueType::DeclaredEnum(_), Value::Str(word)) => {
            ir::SettingValue::Word(word)
        }
        (ValueType::List(item), Value::List(items))
            if matches!(**item, ValueType::Enum(_) | ValueType::DeclaredEnum(_)) =>
        {
            ir::SettingValue::List(items.into_iter().map(|v| shaped(item, v)).collect())
        }
        (_, value) => ir::SettingValue::Value(value),
    }
}

/// The value of a list key written as something other than a list or one of its words
/// (§4.3), `value`, as the list it means: a list as itself, `nil` as the optional list's
/// own value, as the checker takes it, anything else as the list of it, each member of an
/// enum item as its word.
pub(crate) fn lone_value(item: &ValueType, value: Value) -> ir::SettingValue {
    let words = matches!(item, ValueType::Enum(_) | ValueType::DeclaredEnum(_));
    match value {
        nil @ Value::Nil => ir::SettingValue::Value(nil),
        Value::List(items) if words => {
            ir::SettingValue::List(items.into_iter().map(|v| shaped(item, v)).collect())
        }
        list @ Value::List(_) => ir::SettingValue::Value(list),
        one if words => ir::SettingValue::List(vec![shaped(item, one)]),
        one if matches!(item, ValueType::Or(..)) => {
            ir::SettingValue::List(vec![ir::SettingValue::Value(one)])
        }
        one => ir::SettingValue::Value(Value::List(vec![one])),
    }
}

/// Whether `expr`, a value of setting `key` that takes one of `words`, is written as a
/// word, which settles it: one of them, bare, is valid; a quoted one is reported; a bare name
/// that names nothing is `key`'s word error. Any other value is the caller's. A hint
/// writes `write` ahead of a word: the key for a whole value or a list item, and the
/// entry's `key:` for a map entry.
fn word_spelling<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &str,
    expr: &'a Expr,
    words: &[String],
    write: &str,
) -> bool {
    let takes = || format!("{key} takes {}", or_list(words));
    known_word(cx, key, expr, words, takes, write) || quoted_word(cx, expr, words)
}

/// Whether `expr` is written as a word that settles it: a bare one of `words` is valid, a bare
/// name that names nothing is reported as `key`'s word error with the note `takes` gives.
fn known_word<'a, C: SettingsCx<'a>>(
    cx: &mut C,
    key: &str,
    expr: &'a Expr,
    words: &[String],
    takes: impl FnOnce() -> String,
    write: &str,
) -> bool {
    let Some(word) = written_word(expr) else {
        return false;
    };
    if words.iter().any(|w| w == word) {
        return true;
    }
    if cx.resolves(word, expr.span) {
        return false;
    }
    cx.push(word_error(expr.span, key, word, words, takes(), write));
    true
}

/// A value of `key`, which takes one of afkd's or a plugin's `words`, that is no word: no
/// type names those words, so no constant or call holds one (§5.2).
fn not_a_word<'a, C: SettingsCx<'a>>(cx: &mut C, key: &str, expr: &'a Expr, words: &[String]) {
    if !matches!(expr.kind, ExprKind::Name(_)) {
        cx.ty(expr, None);
    }
    cx.push(
        Diagnostic::error(expr.span, format!("{key} takes a bare word"))
            .hint(format!("write one of {}", or_list(words))),
    );
}

/// Bare `word`, which names nothing, where a value of `ty` is wanted.
fn unknown_word<'a, C: SettingsCx<'a>>(cx: &mut C, word: &str, span: Span, ty: &ValueType) {
    let mut diag = Diagnostic::error(span, format!("unknown name \"{word}\""));
    let hint = match (ty, word) {
        (_, word) if null_word(word) => Some(NO_NULL.to_owned()),
        (ValueType::Str(_), _) => Some(format!("a string is quoted: \"{word}\"")),
        (ValueType::Bool, word) => boolean_spelling(word)
            .map(|b| format!("did you mean \"{b}\"?"))
            .or_else(|| cx.near(word, ty)),
        _ => cx.near(word, ty),
    };
    diag = diag.hint(hint.unwrap_or_else(|| match ty {
        ValueType::Sandbox => format!("declare it: {word} :: jail {{ … }}"),
        ValueType::Queue => format!("declare it: {word} :: queue {{ … }}"),
        ty => format!("write {}", example(ty)),
    }));
    cx.push(diag);
}

/// Whether `expr` is a plain string literal of one of `words`, a bare word quoted, which
/// it reports.
fn quoted_word<'a, C: SettingsCx<'a>>(cx: &mut C, expr: &Expr, words: &[String]) -> bool {
    let ExprKind::Str(lit) = &expr.kind else {
        return false;
    };
    let Some(word) = lit.plain().filter(|text| words.iter().any(|w| w == text)) else {
        return false;
    };
    cx.push(
        Diagnostic::error(expr.span, format!("{word} is a bare word here"))
            .hint(format!("write {word}, without quotes")),
    );
    true
}

/// `key has no value "word"` at `span`, where one of `words` is wanted: the word `key`
/// takes for nothing when `word` is `none`, else the nearest of them, or the first written
/// out after `write`, with the note `takes` saying what `key` takes.
pub(crate) fn word_error(
    span: Span,
    key: &str,
    word: &str,
    words: &[String],
    takes: String,
    write: &str,
) -> Diagnostic {
    let candidates: Vec<&str> = words.iter().map(String::as_str).collect();
    let nothing = NONE_WORDS
        .iter()
        .find(|(name, fresh)| word == "none" && *name == key && candidates.contains(fresh));
    let hint = match (nothing, nearest(word, &candidates), words.first()) {
        (Some((_, fresh)), ..) => format!("write {write} {fresh}"),
        (None, Some(near), _) => format!("did you mean \"{near}\"?"),
        (None, None, Some(first)) => format!("write one of its words, such as {write} {first}"),
        (None, None, None) => format!("{key} takes no bare word"),
    };
    Diagnostic::error(span, format!("{key} has no value \"{word}\""))
        .hint(hint)
        .note(takes)
}

/// A bare `word` written for a sandbox's `network` at `span`: one of [`OLD_NETWORK_WORDS`], an
/// error whose hint writes its list form, or any other word, an unknown name whose hint
/// writes an entry.
fn network_word<'a, C: SettingsCx<'a>>(cx: &mut C, word: &str, span: Span) {
    let diag = match OLD_NETWORK_WORDS.iter().find(|(old, _)| *old == word) {
        Some((_, hint)) => {
            Diagnostic::error(span, format!("network has no value \"{word}\"")).hint(*hint)
        }
        None => Diagnostic::error(span, format!("unknown name \"{word}\""))
            .hint("write its entries, as network [ \"github.com:443\" ]"),
    };
    cx.push(diag.note("network takes a list of name:port entries"));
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
        ValueType::Str(StrRule::Size { .. }) => "\"8G\"".into(),
        ValueType::Str(StrRule::NetworkEntry) => "\"github.com:443\"".into(),
        ValueType::Str(StrRule::EnvName) => "\"HOME\"".into(),
        ValueType::Str(_) | ValueType::Password => "\"…\"".into(),
        ValueType::Duration => "5m".into(),
        ValueType::Time => "time.now()".into(),
        ValueType::Enum(words) | ValueType::Or(_, words) => {
            words.first().cloned().unwrap_or_else(|| "…".into())
        }
        ValueType::DeclaredEnum(e) => e.members.first().cloned().unwrap_or_else(|| "…".into()),
        ValueType::PluginStruct(of) => format!("{}{{ … }}", of.shown()),
        ValueType::StructRef { install, name } => format!("{}.{name}{{ … }}", leaf(install)),
        ValueType::List(item) | ValueType::Optional(item, _) => example(item),
        ValueType::Map(..) => "{ … }".into(),
        ValueType::Sandbox => "<jail>".into(),
        ValueType::Queue => "<queue>".into(),
        ValueType::Instances => format!("{}(1)", INSTANCES_FORMS[0]),
        ValueType::Slot(sig) | ValueType::Proc(sig, _) => format!("{} {{ … }}", sig.value()),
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

/// The error for `text`, written at `span` where an environment variable's name goes: a
/// service's `env` key or an entry of a sandbox's `env`, with `hint` writing it as one.
fn not_an_env_name(span: Span, text: &str, hint: String) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("\"{text}\" is not an environment variable name"),
    )
    .note("a name is letters, digits and _, not starting with a digit")
    .hint(hint)
}

/// The hint that writes `text`, an entry of a sandbox's `env`, as the quoted name it
/// meant: a shell's `$` or `${…}` around it dropped, a brace left unclosed too, since the
/// entry names the variable rather than reading it, and an entry with no letter or digit in
/// it pointed at an example.
fn listed_env_name(text: &str) -> String {
    let name = text.strip_prefix('$').map_or(text, |rest| {
        let braced = rest.strip_prefix('{').unwrap_or(rest);
        braced.strip_suffix('}').unwrap_or(braced)
    });
    if name.chars().any(|c| c.is_ascii_alphanumeric()) {
        format!("write \"{}\"", env_name(name))
    } else {
        "write a name, as \"HOME\"".to_owned()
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

/// The environment a settings file's `env.get(…)` reads.
type Env<'e> = dyn Fn(&str) -> Option<String> + 'e;

/// Reads settings-only `file`, which checked clean against `schema`, as what it sets: a
/// bare word as a word, every other value evaluated, `nil` as `nil` and
/// `env.get(…)` read from `env` (§16.4).
pub(crate) fn file_settings(
    file: &SettingsFile,
    schema: &Schema,
    env: &Env<'_>,
) -> Result<ir::Settings, Diagnostic> {
    let cx = FileCx {
        file,
        env: Some(env),
        diags: Vec::new(),
    };
    cx.settings(file.body.settings.iter(), Keys::Schema(schema))
}

/// Checks settings-only `file` against `schema`: its values are literals, `nil` for a `T?`
/// key, and `env.get(…)` only, whose `??` falls back on a literal or on a `fail(…)` that
/// fails the load when the variable is unset (§16.4, §4.1). With no `env`, a check that
/// only types, no variable is read and no `fail(…)` fallback fails the load.
pub(crate) fn check_file(
    file: &SettingsFile,
    schema: &Schema,
    site: &BodySite,
    env: Option<&Env<'_>>,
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

/// [`SettingsCx`] for a settings-only file: no names, no code, `env.get(…)` read at load,
/// and a `fail(…)` only as the right side of `??`.
struct FileCx<'f> {
    file: &'f SettingsFile,
    /// The environment `env.get(…)` reads, or `None` in a check that only types, which reads
    /// no variable and trips no fallback.
    env: Option<&'f Env<'f>>,
    diags: Vec<Diagnostic>,
}

impl FileCx<'_> {
    /// The variable name of `env.NAME`, an error (§14.6), if `expr` is that: `env.get` and
    /// `env.vars` are functions.
    fn env_name(expr: &Expr) -> Option<&str> {
        let ExprKind::Field { base, member } = &expr.kind else {
            return None;
        };
        match (&base.kind, member) {
            (ExprKind::Name(ns), Member::Name(var))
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
            (ExprKind::Name(ns), Member::Name(f), [arg])
                if ns == "env"
                    && f.name == "get"
                    && arg.name.as_ref().is_none_or(|name| name.name == "name") =>
            {
                Some(&arg.value)
            }
            _ => None,
        }
    }

    /// The call and its reason, when `expr` is a `fail(…)` through any parentheses with no
    /// argument or one, passed in its place as `reason` is (§6.6): the right side of `??` that
    /// fails the load (§4.1). A file binds no names, so `fail` is the prelude's.
    fn fallback_fail(expr: &Expr) -> Option<(&Expr, Option<&Expr>)> {
        let call = strip_parens(expr);
        let ExprKind::Call { callee, args } = &call.kind else {
            return None;
        };
        if !matches!(&callee.kind, ExprKind::Name(name) if name == "fail") {
            return None;
        }
        match args.as_slice() {
            [] => Some((call, None)),
            [arg] if arg.name.is_none() => Some((call, Some(&arg.value))),
            _ => None,
        }
    }

    /// `call`, a `fail(…)` with `reason` that `lhs ?? …` falls back on: the reason is typed
    /// as a `str`, and the load fails at the call when `lhs` is `nil` (§4.1).
    fn fallback(&mut self, lhs: &Expr, call: &Expr, reason: Option<&Expr>) {
        if let Some(reason) = reason {
            let ty = self.typed(reason, Some(&Type::String));
            if !ty.fits(&Type::String) {
                self.not_a_string(reason, &ty, None);
            }
        }
        if self.env.is_none() || self.evaluate(lhs) != Some(Value::Nil) {
            return;
        }
        let text = match reason.map(|reason| self.evaluate(reason)) {
            None => "failed".to_owned(),
            Some(Some(Value::Str(text))) => text,
            // A reason that is not a string is reported above.
            Some(_) => return,
        };
        self.diags.push(fallback_failed(call.span, &text));
    }

    /// `expr`, of type `found`, where a string is needed, with `hint` when there is one.
    fn not_a_string(&mut self, expr: &Expr, found: &Type, hint: Option<String>) {
        let mut diag = Diagnostic::error(expr.span, format!("expected str, found {found}"));
        if let Some(hint) = hint {
            diag = diag.hint(hint);
        }
        self.diags.push(diag);
    }

    /// `expr`'s type as a settings file types its values: a literal's own, `nil`'s the `T?` it
    /// is `expected` as, and `env.get(…)`'s a `str?`, which `??` gives a fallback, a `fail(…)`
    /// among them. What is wrong inside `expr` is reported here, a `nil` where no `T?` is
    /// expected and a value of any other form included, and typed `Unknown`, so the caller
    /// reports no second mismatch. A `fail(…)` fallback that runs is reported here too.
    fn typed(&mut self, expr: &Expr, expected: Option<&Type>) -> Type {
        match &expr.kind {
            ExprKind::Int(_) => Type::Int,
            ExprKind::Float(_) => Type::Float,
            ExprKind::Duration { .. } => Type::Duration,
            ExprKind::Bool(_) => Type::Bool,
            // Type `nil` as the `T?` it is expected as, and refuse it, as code does, where a
            // type that is not optional is expected, or none (§5.7).
            ExprKind::Nil => match expected {
                Some(ty @ (Type::Optional(_) | Type::Unknown)) => ty.clone(),
                Some(ty) => {
                    let wanted = ty.to_string();
                    let optional = Type::optional(ty.clone()).to_string();
                    let hint = only_optional_holds_nil(&wanted, &optional);
                    self.diags.push(found_nil(expr.span, &wanted).hint(hint));
                    Type::Unknown
                }
                None => {
                    self.diags.push(
                        Diagnostic::error(expr.span, "nil has no type here")
                            .hint("nil is a value only of a key whose type is a T?"),
                    );
                    Type::Unknown
                }
            },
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
                                .hint(INTERPOLATES_HINT),
                            );
                        }
                    }
                }
                Type::String
            }
            ExprKind::Paren(inner) | ExprKind::Ask(inner) => self.typed(inner, expected),
            ExprKind::Unary {
                op: ast::UnaryOp::Neg,
                operand,
            } if matches!(
                operand.kind,
                ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Duration { .. }
            ) =>
            {
                self.typed(operand, None)
            }
            ExprKind::List(items) => self.collection(items.iter().collect(), expected, true),
            ExprKind::Map(entries) => {
                let values = entries.iter().map(|entry| &entry.value).collect();
                self.collection(values, expected, false)
            }
            // A variable's value is a string, `nil` when it is unset (§14.6).
            ExprKind::Call { .. } if Self::env_get(expr).is_some() => {
                let name = Self::env_get(expr).expect("an env.get call");
                let ty = self.typed(name, Some(&Type::String));
                if !ty.fits(&Type::String) {
                    let shown = &self.file.source.text()[name.span.start..name.span.end];
                    let hint = mismatch_hint(shown, name, &Type::String, &ty, false, false);
                    self.not_a_string(name, &ty, hint);
                }
                Type::optional(Type::String)
            }
            // `left ?? right` (§6.4): the left side is a `str?`, and the right side the
            // string it falls back to, a `str?` that chains on to another `??`, or a
            // `fail(…)` that fails the load when the left side is `nil` (§4.1).
            ExprKind::Binary {
                op: ast::BinaryOp::Coalesce,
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
                let ty = match Self::fallback_fail(rhs) {
                    Some((call, reason)) => {
                        self.fallback(lhs, call, reason);
                        Type::Never
                    }
                    None => self.typed(rhs, Some(&Type::String)),
                };
                if ty == Type::Unknown {
                    // A fallback already reported may be nil or not, so a `??` after it
                    // is not judged either.
                    Type::Unknown
                } else if ty.fits(&Type::String) {
                    Type::String
                } else if ty.fits(&Type::optional(Type::String)) {
                    ty
                } else {
                    let hint = "the default of a variable is a str: write \"…\"";
                    self.not_a_string(rhs, &ty, Some(hint.to_owned()));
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

    /// A list literal's items, or a map literal's values when not `list`: each typed
    /// against the expected collection's item type, the collection of the one type they
    /// share, a map keyed by the expected map's key type, else by `str`. Items of more than
    /// one type are not reported: a collection typed whole here is never where one fits (a
    /// list key checks item by item), so the value holding it is reported instead.
    fn collection(&mut self, values: Vec<&Expr>, expected: Option<&Type>, list: bool) -> Type {
        let item = match (expected, list) {
            (Some(Type::List(item)), true) | (Some(Type::Map(_, item)), false) => Some(&**item),
            _ => None,
        };
        let mut common: Option<Type> = None;
        for value in values {
            let ty = self.typed(value, item);
            common = Some(match common {
                None => ty,
                Some(c) => c.join(&ty).unwrap_or(c),
            });
        }
        let item = Box::new(common.or_else(|| item.cloned()).unwrap_or(Type::Unknown));
        match expected {
            _ if list => Type::List(item),
            Some(Type::Map(key, _)) => Type::Map(key.clone(), item),
            _ => Type::Map(Box::new(Type::String), item),
        }
    }

    /// `expr`'s value at load: a literal, `nil` among them, or `env.get(…)` read from the
    /// file's environment, `nil` when the variable is unset; `None` for anything else, and
    /// for `env.get(…)` with no environment.
    fn evaluate(&self, expr: &Expr) -> Option<Value> {
        load_time_value(expr, &|expr| {
            if matches!(expr.kind, ExprKind::Nil) {
                return Some(Value::Nil);
            }
            let Value::Str(name) = self.evaluate(Self::env_get(expr)?)? else {
                return None;
            };
            Some((self.env?)(&name).map_or(Value::Nil, Value::Str))
        })
    }
}

/// What the keys of settings being read take.
#[derive(Clone, Copy)]
enum Keys<'k> {
    /// What their schema says.
    Schema(&'k Schema),
    /// Nothing known: the body of a key that takes none.
    Untyped,
}

impl FileCx<'_> {
    /// `settings`, which checked clean against `keys`, evaluated: a word as a word, a
    /// nested body as a tree, empty braces as an empty tree, a list key's lone value as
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
                    Keys::Untyped => None,
                };
                let value = match &setting.value {
                    SettingValue::Expr(expr) => self.value(ty, expr)?,
                    SettingValue::Body(body) => {
                        ir::SettingValue::Tree(self.settings(body.settings.iter(), Keys::Untyped)?)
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

    /// `expr`, the value of a key taking `ty`, as [`Self::setting`] shapes it, or of a key
    /// nothing types: a bare name as a word, anything else evaluated.
    fn value(&self, ty: Option<&ValueType>, expr: &Expr) -> Result<ir::SettingValue, Diagnostic> {
        let read = match (ty, &expr.kind) {
            (Some(ty), _) => self.setting(ty, expr),
            (None, ExprKind::Name(name)) => Some(ir::SettingValue::Word(name.clone())),
            (None, _) => self.evaluate(expr).map(ir::SettingValue::Value),
        };
        read.ok_or_else(|| Diagnostic::error(expr.span, "cannot read this value at load"))
    }

    /// `expr`, the value of a key taking `ty`, as `build.rs` shapes a setting: a bare word as
    /// a word, an optional key's value as the type it holds, `nil` as `nil`,
    /// a list of words item by item, a list key's lone value as the list it means, anything
    /// else read by [`Self::typed_value`]; `None` when it cannot be read.
    fn setting(&self, ty: &ValueType, expr: &Expr) -> Option<ir::SettingValue> {
        let word = |word: &str| ir::SettingValue::Word(word.to_owned());
        if let Some(found) = setting_word(ty, expr) {
            return Some(word(found));
        }
        match (ty, &expr.kind) {
            (ValueType::Optional(inner, _), _) => self.setting(inner, expr),
            (ValueType::List(item), ExprKind::List(items))
                if matches!(
                    **item,
                    ValueType::Enum(_) | ValueType::DeclaredEnum(_) | ValueType::Or(..)
                ) =>
            {
                let items = items.iter().map(|value| self.setting(item, value));
                items.collect::<Option<_>>().map(ir::SettingValue::List)
            }
            (ValueType::List(item), kind) if !matches!(kind, ExprKind::List(_)) => {
                match setting_word(item, expr) {
                    Some(found) => Some(ir::SettingValue::List(vec![word(found)])),
                    None => self.typed_value(item, expr).map(|v| lone_value(item, v)),
                }
            }
            (_, ExprKind::Name(name)) => Some(word(name)),
            _ => self.typed_value(ty, expr).map(ir::SettingValue::Value),
        }
    }

    /// `expr`, a value of `ty`, evaluated: a bare word as its name, where `ty`
    /// takes it, an optional's as the type it holds, and a list or map literal item by item
    /// as its item type takes them, so a word in an entry reads as its name (§5.2).
    fn typed_value(&self, ty: &ValueType, expr: &Expr) -> Option<Value> {
        if let Some(found) = setting_word(ty, expr) {
            return Some(Value::Str(found.to_owned()));
        }
        match (ty, &expr.kind) {
            (ValueType::Optional(inner, _), _) => self.typed_value(inner, expr),
            (ValueType::List(item), ExprKind::List(items)) => items
                .iter()
                .map(|value| self.typed_value(item, value))
                .collect::<Option<_>>()
                .map(Value::List),
            (ValueType::Map(item, _), ExprKind::Map(entries)) => entries
                .iter()
                .map(|entry| {
                    Some((
                        entry.key.name.clone(),
                        self.typed_value(item, &entry.value)?,
                    ))
                })
                .collect::<Option<_>>()
                .map(Value::Map),
            _ => self.evaluate(expr),
        }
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
            // A settings file declares no enum, so no member carries values.
            _ => carrying_hint(expr, want, found, &|_, _| 0)
                .or_else(|| mismatch_hint(shown, expr, want, found, false, false))
                .or_else(|| members_hint(want)),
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

    fn named(&mut self, _key: &Key, _sig: &SlotSig, _expr: &'a Expr) -> bool {
        // No file schema has a slot.
        false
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

    /// Every compiled-in schema and each fixture agent kind's, by name.
    fn all() -> Vec<(String, Schema)> {
        let mut out = vec![
            ("queue".to_owned(), queue()),
            ("jail".to_owned(), sandbox()),
            ("service".to_owned(), service_reserved()),
            ("claims".to_owned(), claim_common()),
            ("daemon".to_owned(), daemon()),
        ];
        for decl in crate::agent::fixture() {
            out.push((decl.kind.clone(), decl.schema()));
        }
        for kind in TRIGGER_KINDS {
            out.push((kind.to_owned(), trigger(kind).unwrap().settings));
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
            (ValueType::DeclaredEnum(e), Value::Str(word)) => e.has(word),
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

    /// A field `name` of type `ty`, a secret one where `secret`.
    fn field(name: &str, ty: ValueType, secret: bool) -> StructField {
        StructField {
            name: name.to_owned(),
            ty,
            default: None,
            secret,
        }
    }

    /// A reference to `@test/bot`'s struct `name`, as a stored field names it.
    fn named(name: &str) -> ValueType {
        ValueType::StructRef {
            install: "@test/bot".to_owned(),
            name: name.to_owned(),
        }
    }

    /// `ty?`.
    fn optional(ty: ValueType) -> ValueType {
        let checked = Type::optional(ty.checked());
        ValueType::Optional(Box::new(ty), checked)
    }

    /// `@test/bot`'s structs: a `Message` that holds a `Chat`, its own reply and a list of
    /// lists of `User`s, a `Chat` that holds its owner `User`, whose `token` is secret.
    fn bot() -> StructTable {
        let of = |name: &str, fields: Vec<StructField>| StructSchema {
            install: "@test/bot".to_owned(),
            name: name.to_owned(),
            fields,
        };
        StructTable::new(
            "@test/bot",
            [
                of(
                    "User",
                    vec![
                        field("name", ValueType::string(), false),
                        field("token", ValueType::string(), true),
                    ],
                ),
                of(
                    "Chat",
                    vec![
                        field("id", ValueType::Int { min: 0, max: 99 }, false),
                        field("owner", named("User"), false),
                    ],
                ),
                of(
                    "Message",
                    vec![
                        field("text", ValueType::string(), false),
                        field("chat", named("Chat"), false),
                        field("reply_to_message", optional(named("Message")), false),
                        field(
                            "reviewers",
                            ValueType::list(ValueType::list(named("User"))),
                            false,
                        ),
                    ],
                ),
            ],
        )
    }

    /// A struct value of the fields `entries`.
    fn record(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn text(text: &str) -> Value {
        Value::Str(text.to_owned())
    }

    #[test]
    fn a_self_recursive_struct_has_a_finite_debug_and_compares_by_identity() {
        let table = bot();
        let message = table.struct_type("Message").unwrap();
        assert_eq!(format!("{message:?}"), "StructType(\"bot.Message\")");

        // The reply's type is the struct itself, however far it is walked.
        let reply = message.named_field_type("reply_to_message").unwrap();
        let shown = format!("{reply:?}");
        assert!(
            shown.contains("PluginStruct(StructType(\"bot.Message\"))") && shown.len() < 300,
            "{shown}"
        );
        let ValueType::Optional(inner, _) = &reply else {
            panic!("an optional reply, not {reply:?}");
        };
        assert_eq!(**inner, ValueType::PluginStruct(message.clone()));
        let ValueType::PluginStruct(again) = &**inner else {
            panic!("a struct, not {inner:?}");
        };
        assert_eq!(
            again.named_field_type("reply_to_message").unwrap(),
            reply,
            "the type one step in is the type one step out"
        );

        // Two types are the same by the plugin and the name, not by the table they hold.
        let other = StructTable::new("@test/bot", (&table).into_iter().map(|(_, of)| of.clone()));
        assert_eq!(message, other.struct_type("Message").unwrap());
        assert_ne!(message, table.struct_type("Chat").unwrap());
        let stranger = StructTable::new(
            "@test/other",
            [StructSchema {
                install: "@test/other".to_owned(),
                name: "Message".to_owned(),
                fields: vec![field("text", ValueType::string(), false)],
            }],
        );
        assert_ne!(message, stranger.struct_type("Message").unwrap());
        assert_eq!(table.struct_type("Nope"), None);
    }

    #[test]
    fn a_stored_reference_is_the_type_it_names_to_the_checker() {
        let reference = optional(named("Message"));
        assert_eq!(
            reference.checked(),
            Type::optional(Type::PluginStruct {
                install: "@test/bot".to_owned(),
                name: "Message".to_owned(),
            })
        );
        assert_eq!(
            ValueType::list(ValueType::list(named("User"))).ty(),
            Some(Type::List(Box::new(Type::List(Box::new(
                Type::PluginStruct {
                    install: "@test/bot".to_owned(),
                    name: "User".to_owned(),
                }
            )))))
        );
    }

    #[test]
    fn holds_secrets_ends_on_a_cycle_and_finds_a_secret_two_structs_deep() {
        let table = bot();
        let message = table.struct_type("Message").unwrap();
        // `Message` reaches itself through its reply, and a `User`'s token through its chat.
        assert!(holds_secrets(&ValueType::PluginStruct(message.clone())));
        assert!(holds_secrets(&ValueType::list(optional(
            ValueType::PluginStruct(message.clone())
        ))));
        assert_eq!(
            message.find_field(&|field, _| field.secret).as_deref(),
            Some("chat.owner.token")
        );

        // A struct that holds itself and nothing secret has none, and the walk ends.
        let ring = StructTable::new(
            "@test/bot",
            [StructSchema {
                install: "@test/bot".to_owned(),
                name: "Node".to_owned(),
                fields: vec![
                    field("label", ValueType::string(), false),
                    field("next", optional(named("Node")), false),
                    field("kids", ValueType::list(named("Node")), false),
                ],
            }],
        );
        let node = ring.struct_type("Node").unwrap();
        assert!(!holds_secrets(&ValueType::PluginStruct(node)));
        assert!(!holds_secrets(&ValueType::string()));
    }

    #[test]
    fn typed_secrets_collects_a_nested_token_and_the_tokens_of_a_list_of_lists() {
        let table = bot();
        let message = ValueType::PluginStruct(table.struct_type("Message").unwrap());
        let user =
            |name: &str, token: &str| record(&[("name", text(name)), ("token", text(token))]);
        let chat = record(&[("id", Value::Int(7)), ("owner", user("ada", "owner-token"))]);
        let reply = record(&[
            ("text", text("hi")),
            ("chat", chat.clone()),
            ("reply_to_message", Value::Nil),
            ("reviewers", Value::List(vec![])),
        ]);
        let value = record(&[
            ("text", text("hello")),
            ("chat", chat),
            ("reply_to_message", reply),
            (
                "reviewers",
                Value::List(vec![
                    Value::List(vec![user("bo", "tok-a"), user("cy", "tok-b")]),
                    Value::List(vec![user("di", "tok-c")]),
                ]),
            ),
        ]);
        let mut found = Secrets::new();
        typed_secrets(&value, &message, &mut found);
        assert_eq!(
            found.iter().collect::<Vec<_>>(),
            ["owner-token", "tok-a", "tok-b", "tok-c"]
        );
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
        assert!(words.iter().any(|w| w == "Last_Weekday"));
        assert!(words.iter().any(|w| w == "Fifth_Sun"));
        assert_eq!(words[0], "Last");
    }

    #[test]
    fn an_agents_tool_item_names_its_tool() {
        for (item, rule, tool, server) in [
            ("Edit", None, "Edit", None),
            ("Read", None, "Read", None),
            ("Bash(make *)", Some("Bash"), "Bash", None),
            ("Bash(echo \"a (b)\")", Some("Bash"), "Bash", None),
            (
                "mcp__linear__get_issue",
                None,
                "mcp__linear__get_issue",
                Some("linear"),
            ),
            (
                "mcp__jira_cloud__create_issue",
                None,
                "mcp__jira_cloud__create_issue",
                Some("jira_cloud"),
            ),
            ("mcp__a__b__t", None, "mcp__a__b__t", Some("a")),
            (
                "mcp__jïra_日本__create_issue",
                None,
                "mcp__jïra_日本__create_issue",
                Some("jïra_日本"),
            ),
            ("mcp__linear__*", None, "mcp__linear__*", None),
            ("mcp__linear__", None, "mcp__linear__", None),
            ("mcp__linear", None, "mcp__linear", None),
            ("mcp__*", None, "mcp__*", None),
            (
                "mcp__linear__get_issue(x)",
                Some("mcp__linear__get_issue"),
                "mcp__linear__get_issue",
                None,
            ),
            (
                "WebFetch(domain:日本.example)",
                Some("WebFetch"),
                "WebFetch",
                None,
            ),
        ] {
            assert_eq!(rule_tool(item), rule, "{item}");
            assert_eq!(item_tool(item), tool, "{item}");
            assert_eq!(mcp_tool_server(item), server, "{item}");
        }
    }

    #[test]
    fn agent_effort_sets_follow_the_kind() {
        let agent =
            |kind: &str| crate::agent::find(crate::agent::fixture(), kind).map(AgentDecl::schema);
        let effort = |kind: &str| agent(kind).unwrap().key("effort").unwrap().ty.clone();
        assert_eq!(
            effort("claude"),
            ValueType::words(&["Low", "Medium", "High", "Xhigh", "Max"])
        );
        assert_eq!(
            effort("codex"),
            ValueType::words(&["Minimal", "Low", "Medium", "High", "Xhigh"])
        );
        assert!(agent("codex").unwrap().key("allow").is_none());
        assert!(agent("claude").unwrap().key("tools").is_none());
        assert!(agent("kanban").is_none());
        // afkd's common keys come first.
        let claude = agent("claude").unwrap();
        assert_eq!(&claude.names()[..3], ["timeout", "skills", "session"]);
        assert_eq!(
            claude.key("session").unwrap().ty,
            ValueType::words(&["Fresh", "Per_Item", "Shared"])
        );
    }

    #[test]
    fn nothing_is_fresh_or_an_empty_network_and_none_is_pointed_there() {
        let default = |schema: Schema, key: &str| schema.key(key).unwrap().default.clone();
        assert_eq!(
            default(worker_common(), "session"),
            Some(str_value("Fresh"))
        );
        assert_eq!(default(sandbox(), "network"), Some(Value::List(Vec::new())));
        let hint = |key: &str, word: &str, words: &[&str]| {
            let words: Vec<String> = words.iter().map(ToString::to_string).collect();
            let diag = word_error(Span::default(), key, word, &words, String::new(), key);
            diag.labels[0].message.clone()
        };
        assert_eq!(
            hint("session", "none", &["Fresh", "Per_Item", "Shared"]),
            "write session Fresh"
        );
        // A key of the same name whose words hold no such word gets the generic hint.
        assert_eq!(
            hint("session", "none", &["wired", "wireless"]),
            "write one of its words, such as session wired"
        );
        assert_eq!(
            hint("session", "nope", &["Fresh", "Per_Item", "Shared"]),
            "write one of its words, such as session Fresh"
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
            assert_eq!(on_run(kind), "(run: afkd.Run)", "{kind}");
        }
        assert_eq!(on_run("fswatch"), "(run: afkd.Run, changes: list[str])");
        assert_eq!(
            on_run("webhook"),
            "(run: afkd.Run, request: webhook.Request)"
        );
        let start = service(&trigger("daily").unwrap());
        let ValueType::Slot(sig) = &start.key("on_start").unwrap().ty else {
            panic!("on_start is a slot");
        };
        assert_eq!((sig.timing, sig.shown()), (Timing::Base, "none".into()));
        assert_eq!(sig.head("on_start"), "on_start proc()");
    }

    #[test]
    fn daily_and_hourly_day_take_what_time_weekday_returns() {
        let rets = stdlib::lookup(Some("time"), "weekday")
            .unwrap()
            .signature()
            .rets;
        let [weekday] = rets.as_slice() else {
            panic!("time.weekday returns one value: {rets:?}");
        };
        assert_eq!(*weekday, Type::weekday());
        let day = |kind: &str| {
            trigger(kind)
                .unwrap()
                .settings
                .key("day")
                .unwrap()
                .ty
                .clone()
        };
        for kind in ["daily", "hourly"] {
            assert_eq!(
                day(kind).ty(),
                Some(Type::List(Box::new(weekday.clone()))),
                "{kind}'s day is a list of what time.weekday returns"
            );
        }
        // A monthly day is a day of the month, not of the week.
        assert_eq!(
            day("monthly"),
            ValueType::list(ValueType::Or(
                Box::new(ValueType::Int { min: 1, max: 31 }),
                monthly_day_words(),
            ))
        );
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
        assert_eq!(post.head("on_done"), "on_done proc(run, item, outcome)");
        assert_eq!(
            post.shown(),
            "(run: afkd.Run, item: kanban.Card, outcome: afkd.Outcome)"
        );
        assert_eq!(run_params(None), [SlotParam::new("run", Type::Run)]);
    }

    #[test]
    fn every_kind_takes_on_fail_passed_the_run_and_the_outcome() {
        let on_fail = |kind: &KindSchema| match service(kind).key("on_fail").map(|k| k.ty.clone()) {
            Some(ValueType::Slot(sig)) => sig,
            other => panic!("on_fail is {other:?}"),
        };
        for name in TRIGGER_KINDS {
            let sig = on_fail(&trigger(name).unwrap());
            assert_eq!(sig.timing, Timing::PostRun, "{name}");
            assert_eq!(
                sig.shown(),
                "(run: afkd.Run, outcome: afkd.Outcome)",
                "{name}"
            );
            assert_eq!(sig.head("on_fail"), "on_fail proc(run, outcome)", "{name}");
        }
        let item = Type::Handle {
            install: "@test/kanban".into(),
            name: "Card".into(),
        };
        let own = SlotSig::new(Timing::PostRun, hook_params(Timing::PostRun, Some(item)));
        let declares = KindSchema {
            settings: Schema::new(vec![Key::new("on_fail", ValueType::Slot(own.clone()))]),
            ..KindSchema::default()
        };
        assert_eq!(on_fail(&declares), own);
        assert_eq!(
            on_fail(&declares).head("on_fail"),
            "on_fail proc(run, item, outcome)"
        );
        assert_eq!(
            service(&declares)
                .names()
                .iter()
                .filter(|name| **name == "on_fail")
                .count(),
            1
        );
        let none = on_fail(&KindSchema::default());
        assert_eq!(none.head("on_fail"), "on_fail proc(run, outcome)");
        assert_eq!(none.shown(), "(run: afkd.Run, outcome: afkd.Outcome)");
    }

    #[test]
    fn a_plugin_kind_gets_afkds_keys_ahead_of_its_own() {
        let manifest = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", ValueType::string()).required(),
                Key::new("every", ValueType::string()),
            ]),
            claims: true,
            ..KindSchema::default()
        };
        let trigger = plugin_kind(&manifest, false);
        assert!(trigger.claims);
        assert_eq!(trigger.settings.names(), ["every", "max_attempts", "board"]);
        assert!(trigger.settings.key("every").unwrap().jitter);
        let worker = plugin_kind(&manifest, true);
        assert!(!worker.claims);
        assert_eq!(
            &worker.settings.names()[..3],
            ["timeout", "skills", "session"]
        );
    }

    #[test]
    fn lists_read_as_prose() {
        let words = |w: &[&str]| w.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(or_list(&words(&["a"])), "a");
        assert_eq!(or_list(&words(&["a", "b", "c"])), "a, b or c");
        assert!(or_list(&monthly_day_words()).ends_with(", …"));
    }
}
