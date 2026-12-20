//! The proto 2 plugin manifest (reference §13.2-§13.9, `docs/plugins.md`): its typed
//! tables read into [`PluginSchema`], the checker's schema interface; the header is the
//! app's discovery's. [`read`] also holds the rules that make a manifest usable by a
//! config, so each is an install refusal too: every declared name must be spellable in a
//! config, a trigger kind owns the signatures of its run slots, an action's `returns` names
//! any type a parameter takes but `enum`, or a handle type, optional or a list of one, a type
//! names only what the manifest declares and its site takes, optional once and a time only
//! where no setting reads it, and a plugin's kinds, actions, withables, handle types, enums
//! and structs share one namespace. It names no tracker. [`read_agent`] reads the manifest of
//! an agent kind, a plugin's header with an `[agent]` table, into its declaration.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Deserialize;

use crate::ast::{AGENT_CALL, AGENT_CALL_SUFFIX};
use crate::consts::{Entries, Value};
use crate::float::Float;
use crate::lexer::{duration_ms, is_identifier, Keyword};
use crate::naming::{is_type_cased, Case, TYPE_CASE_RULE};
use crate::package::PluginShape;
use crate::parser::{RETIRED_ITEM_TYPES, RETIRED_STR};
use crate::resolve::is_reserved_word;
use crate::schema::{
    self, plugin_enum, CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType,
    PluginSchema, Schema, SlotParam, SlotSig, StructField, StructSchema, StructTable, Timing,
    ValueType, HANDLE_CORE,
};
use crate::types::{article, worker_type, EnumType, Type, AGENT_TYPES};

pub use agent::read_agent;
pub(crate) use agent::KIND_TYPES;

mod agent;

/// The typed tables of a manifest, read from the same text as its header. Unknown fields are
/// tolerated, as in the header's `Manifest`.
#[derive(Debug, Deserialize)]
struct ManifestTables {
    #[serde(default, rename = "enum")]
    enums: Vec<EnumDecl>,
    #[serde(default, rename = "struct")]
    structs: Vec<StructDecl>,
    #[serde(default)]
    handle: Vec<HandleDecl>,
    #[serde(default)]
    kind: Vec<KindDecl>,
    #[serde(default)]
    action: Vec<CallDecl>,
    #[serde(default)]
    value: Vec<ValueDecl>,
    #[serde(default)]
    withable: Vec<CallDecl>,
    #[serde(default)]
    config: Option<ConfigDecl>,
}

/// One `[[kind]]` table.
#[derive(Debug, Deserialize)]
struct KindDecl {
    name: String,
    /// `trigger` or `worker`.
    role: String,
    /// Written as the bare leaf (§16.3).
    #[serde(default)]
    main: bool,
    #[serde(default)]
    claims: bool,
    #[serde(default)]
    setting: Vec<SettingDecl>,
    #[serde(default)]
    slot: Vec<SlotDecl>,
    #[serde(default)]
    reply: Vec<TypedDecl>,
}

/// One `[[enum]]` table: a type of the plugin's whose values are its members.
#[derive(Debug, Deserialize)]
struct EnumDecl {
    name: String,
    #[serde(default)]
    values: Vec<String>,
}

/// One `[[struct]]` table: a type of the plugin's that code builds and passes whole.
#[derive(Debug, Deserialize)]
struct StructDecl {
    name: String,
    #[serde(default)]
    field: Vec<FieldDecl>,
}

/// One `[[struct.field]]` table.
#[derive(Debug, Deserialize)]
struct FieldDecl {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    default: Option<toml::Value>,
    #[serde(default)]
    secret: bool,
}

/// One `[[handle]]` table: a handle type and its fields beyond the core ones.
#[derive(Debug, Deserialize)]
struct HandleDecl {
    name: String,
    #[serde(default)]
    field: Vec<TypedDecl>,
}

/// One `[[kind.setting]]`, `[[config.setting]]` or `[[action.param]]` table: `jitter` is a
/// setting's, `named_only` a param's.
#[derive(Debug, Deserialize)]
struct SettingDecl {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    values: Option<Vec<String>>,
    #[serde(default)]
    jitter: bool,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    default: Option<toml::Value>,
    #[serde(default)]
    named_only: bool,
}

/// One `[[kind.slot]]` table: a run slot of the kind's services, and what it is passed.
#[derive(Debug, Deserialize)]
struct SlotDecl {
    name: String,
    /// `pre` or `post` the run; `on_run`, the run itself, has none.
    #[serde(default)]
    when: Option<String>,
    #[serde(default)]
    param: Vec<TypedDecl>,
}

/// One `[[kind.reply]]`, `[[handle.field]]` or `[[kind.slot.param]]` table: a name and its
/// type.
#[derive(Debug, Deserialize)]
struct TypedDecl {
    name: String,
    #[serde(rename = "type")]
    ty: String,
}

/// One `[[value]]` table, read only for its `name`, which the refusal names: a plugin exposes
/// no values, so the rest of it, whatever its shape, is not looked at.
#[derive(Debug, Deserialize)]
struct ValueDecl {
    name: String,
}

/// One `[[action]]` or `[[withable]]` table: `returns` is an action's.
#[derive(Debug, Deserialize)]
struct CallDecl {
    name: String,
    #[serde(default)]
    param: Vec<SettingDecl>,
    /// What the action gives back: any type a parameter takes but `enum`, or a handle type by
    /// its bare name, optional by a trailing `?` or a `list[…]` of one.
    #[serde(default)]
    returns: Option<String>,
}

/// The `[config]` table.
#[derive(Debug, Deserialize)]
struct ConfigDecl {
    #[serde(default)]
    setting: Vec<SettingDecl>,
}

/// A proto 2 manifest, read.
#[derive(Debug)]
pub struct Manifest {
    /// What a config's checker reads.
    pub schema: PluginSchema,
    /// What `afk plugins` lists, each worded as a config writes it: `service kanban`,
    /// `agent kanban.fast`, `action kanban.move_to`.
    pub listing: Vec<String>,
}

/// The `type` spellings, for the fault naming them.
const TYPES: &str = "int, float, bool, str, duration, time, enum, list[T], map[str, T] or T?";

/// Reads the typed tables of the manifest `text` of plugin `install` (`@scope/leaf`), whose
/// header declares `shape`, or returns the one-line problem that refuses it.
///
/// # Errors
///
/// Returns the one-line problem that refuses `text`: TOML that does not parse, or tables that
/// `shape` or the manifest format does not allow.
pub fn read(text: &str, install: &str, shape: PluginShape) -> Result<Manifest, String> {
    let manifest: ManifestTables =
        toml::from_str(text).map_err(|err| one_line(&err.to_string()))?;

    let provides = !manifest.kind.is_empty()
        || !manifest.action.is_empty()
        || !manifest.withable.is_empty()
        || !manifest.handle.is_empty()
        || !manifest.enums.is_empty()
        || !manifest.structs.is_empty();
    if provides && shape != PluginShape::Provider {
        return Err(format!(
            "declares kinds, actions, withables, handle types, enums or structs, but its shape \
             is `{shape}`; only a `provider` provides them"
        ));
    }
    if manifest.config.is_some() && shape == PluginShape::ConfPack {
        return Err(format!(
            "declares a `[config]` table, but its shape is `{shape}`; only a `companion` or a \
             `provider` has a config file"
        ));
    }

    let leaf = install.rsplit('/').next().unwrap_or(install);
    if leaf == "_" {
        return Err(
            "has the leaf `_`, the discard name; a config names a proto 2 plugin by its leaf"
                .to_owned(),
        );
    }
    if !is_identifier(leaf) {
        return Err(format!(
            "has the leaf `{leaf}`, which is not an identifier; a config names a proto 2 \
             plugin by its leaf, so it matches [A-Za-z_][A-Za-z0-9_]*"
        ));
    }
    if is_reserved_word(leaf) {
        return Err(format!(
            "has the leaf `{leaf}`, which is a reserved word; a config names a proto 2 \
             plugin by its leaf, so it cannot be one"
        ));
    }

    let mut schema = PluginSchema::default();
    let mut listing = Vec::new();
    // Every name in the plugin's one namespace, with what declared it.
    let mut names: BTreeMap<String, &'static str> = BTreeMap::new();

    // The types first, enums before the structs and handles whose fields name them: every
    // other table names them. A type's name is known before its table is read, so a field
    // naming a struct or a handle is refused for what it names, and a struct's field may name
    // any struct, its own included, which is read in two steps: every struct's fields, a field
    // naming a struct as a reference, then the table those references are rooted in.
    let mut types = Types {
        install,
        handle_names: manifest
            .handle
            .iter()
            .map(|decl| decl.name.as_str())
            .collect(),
        struct_names: manifest
            .structs
            .iter()
            .map(|decl| decl.name.as_str())
            .collect(),
        handles: BTreeMap::new(),
        enums: BTreeMap::new(),
        table: StructTable::default(),
    };
    for decl in &manifest.enums {
        type_name("enum", &decl.name)?;
        claim(&mut names, &decl.name, "enum")?;
        let members = read_enum(decl)?;
        types
            .enums
            .insert(decl.name.clone(), plugin_enum(install, &decl.name, members));
    }
    let mut structs = Vec::with_capacity(manifest.structs.len());
    for decl in &manifest.structs {
        type_name("struct", &decl.name)?;
        claim(&mut names, &decl.name, "struct")?;
        structs.push(read_struct(decl, &types)?);
    }
    if let Some(problem) = bare_cycle(&structs) {
        return Err(problem);
    }
    types.table = StructTable::new(install, structs);
    for decl in &manifest.handle {
        type_name("handle type", &decl.name)?;
        claim(&mut names, &decl.name, "handle type")?;
        let read = read_handle(decl, &types)?;
        types.handles.insert(decl.name.clone(), read);
    }
    let types = types;

    let mut mains = manifest.kind.iter().filter(|kind| kind.main);
    if let (Some(first), Some(second)) = (mains.next(), mains.next()) {
        return Err(format!(
            "marks both kind `{}` and kind `{}` main; a plugin has at most one main kind",
            first.name, second.name
        ));
    }
    for decl in &manifest.kind {
        declared("kind", &decl.name, "")?;
        claim(&mut names, &decl.name, "kind")?;
        let (kind, worker) = read_kind(decl, &types)?;
        if decl.main {
            schema.main = Some(decl.name.clone());
        }
        let written = if decl.main {
            leaf.to_owned()
        } else {
            format!("{leaf}.{}", decl.name)
        };
        let role = if worker {
            schema.workers.insert(decl.name.clone(), kind);
            "agent"
        } else {
            schema.triggers.insert(decl.name.clone(), kind);
            "service"
        };
        listing.push(format!("{role} {written}"));
    }
    // afkd reserves each worker kind's agent and reply type names (§9.3), so no type of the
    // plugin's may take one.
    for (kind, main) in schema
        .workers
        .keys()
        .map(|kind| (kind, schema.main.as_deref() == Some(kind.as_str())))
    {
        for suffix in AGENT_TYPES {
            let name = worker_type(kind, main, suffix);
            if let Some(what) = types.kind_of(&name) {
                let reserved = if suffix == "Agent" { "agent" } else { "reply" };
                return Err(format!(
                    "declares {what} `{name}`, which afkd reserves for worker kind \
                     `{kind}`'s {reserved} type; name the {what} otherwise"
                ));
            }
        }
    }
    for decl in &manifest.action {
        declared("action", &decl.name, "")?;
        afkd_call(&schema, "action", &decl.name)?;
        claim(&mut names, &decl.name, "action")?;
        let call = read_call(decl, "action", &types)?;
        schema.actions.insert(decl.name.clone(), call);
        listing.push(format!("action {leaf}.{}", decl.name));
    }
    for decl in &manifest.withable {
        declared("withable", &decl.name, "")?;
        afkd_call(&schema, "withable", &decl.name)?;
        claim(&mut names, &decl.name, "withable")?;
        let call = read_call(decl, "withable", &types)?;
        schema.withables.insert(decl.name.clone(), call);
        listing.push(format!("withable {leaf}.{}", decl.name));
    }

    if let Some(config) = &manifest.config {
        let mut keys = Vec::with_capacity(config.setting.len());
        for decl in &config.setting {
            let key = read_setting(decl, "config setting", "", Site::ConfigSetting, &types)?;
            if keys.iter().any(|k: &Key| k.name == key.name) {
                return Err(format!("declares config setting `{}` twice", key.name));
            }
            keys.push(key);
        }
        schema.config = Some(Schema::new(keys));
    }

    // Last, so a manifest that also breaks a rule above reports that rule.
    if !manifest.value.is_empty() {
        let names: Vec<String> = manifest.value.into_iter().map(|decl| decl.name).collect();
        return Err(values_refusal(&names));
    }

    schema.handles = types.handles;
    schema.enums = types.enums;
    schema.structs = types.table;
    Ok(Manifest { schema, listing })
}

/// Refuses `name` for a manifest's `what` (an action or a withable) when afkd gives the
/// plugin a call of that name: `<leaf>.session(…)` makes a session (§9.5), and
/// `<leaf>.agent(…)` and `<leaf>.<kind>_agent(…)` make agents of `schema`'s worker kinds (§9.1).
fn afkd_call(schema: &PluginSchema, what: &str, name: &str) -> Result<(), String> {
    let makes = if name == crate::stdlib::SESSION {
        "a session".to_owned()
    } else if name == AGENT_CALL {
        "an agent".to_owned()
    } else if let Some(kind) = name
        .strip_suffix(AGENT_CALL_SUFFIX)
        .filter(|kind| schema.workers.contains_key(*kind))
    {
        format!("an agent of worker kind `{kind}`")
    } else {
        return Ok(());
    };
    Err(format!(
        "declares {what} `{name}`, which afkd provides as the call that makes {makes}; name \
         the {what} otherwise"
    ))
}

/// Why a manifest that declares the `[[value]]`s `names` is refused: a plugin exposes no
/// values (§16.3), so "myself" is a parameter's default or an action of its own.
fn values_refusal(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    format!(
        "declares `[[value]]` {}, but plugins expose no values; give \"myself\" as an \
         action parameter's `default`, or as an action that takes no argument",
        names.join(", ")
    )
}

/// Folds a multi-line complaint onto one line: `toml`'s parse errors are three lines (the
/// message, the offending span, and a caret rule); the span rule is dropped and the rest
/// joined.
fn one_line(problem: &str) -> String {
    problem
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with('|') && !line.chars().all(|c| c == '^')
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Holds `name` against the rules every declared name follows: an identifier, not `_`, and
/// not a keyword the lexer would read as one. `owner` is `" on kind `card`"` or empty.
fn declared(what: &str, name: &str, owner: &str) -> Result<(), String> {
    if name == "_" {
        return Err(format!(
            "declares {what} `_`{owner}, the discard name; it cannot name a plugin's {what}"
        ));
    }
    if !is_identifier(name) {
        return Err(format!(
            "declares {what} `{name}`{owner}, which is not an identifier \
             ([A-Za-z_][A-Za-z0-9_]*)"
        ));
    }
    if Keyword::from_word(name).is_some() {
        return Err(format!(
            "declares {what} `{name}`{owner}, which is a keyword; a keyword cannot name a \
             plugin's {what}"
        ));
    }
    Ok(())
}

/// What is wrong with `name`'s case if it is not `Ada_Case`, the case a plugin's enum
/// members and words are written in (reference §1.5; its types are held to a looser rule by
/// `type_name`): the clause ``which is not Ada_Case; name it `X` ``, or `which is not
/// Ada_Case; start it with a letter` where no spelling of it names anything. `None` when the
/// name fits.
fn ada_case_fault(name: &str) -> Option<String> {
    if Case::Ada.fits(name) {
        return None;
    }
    let fix = match Case::Ada.fix(name) {
        Some(fixed) => format!("name it `{fixed}`"),
        None => "start it with a letter".to_owned(),
    };
    Some(format!("which is not {}; {fix}", Case::Ada.label()))
}

/// Holds the name of a type the plugin declares, a `what` (`enum`, `struct` or `handle
/// type`), to what every declared name follows, to the case every type is written in (reference
/// §1.5), so a config names it as it names its own structs, and to a name afkd does not
/// provide for every plugin itself. A type's case is [`is_type_cased`]; the clause refusing it
/// names that rule and the `Ada_Case` spelling, ``which is not cased as a type; a type's name
/// starts with a capital and holds a small letter: name it `X` ``.
fn type_name(what: &str, name: &str) -> Result<(), String> {
    declared(what, name, "")?;
    if !is_type_cased(name) {
        let fix = match Case::Ada.fix(name) {
            Some(fixed) => format!("name it `{fixed}`"),
            None => "start it with a letter".to_owned(),
        };
        return Err(format!(
            "declares {what} `{name}`, which is not cased as a type; {TYPE_CASE_RULE}: {fix}"
        ));
    }
    if name == "Error" {
        return Err(format!(
            "declares {what} `Error`, which afkd provides for every plugin as its actions' \
             error type; name the {what} otherwise"
        ));
    }
    Ok(())
}

/// Holds `name`, a `what` declared `owner` (`field` `` on struct `Ticket` ``), to what every
/// declared name follows and to the case a config writes a field in (reference §1.5).
fn lower_snake(what: &str, name: &str, owner: &str) -> Result<(), String> {
    declared(what, name, owner)?;
    if Case::Lower.fits(name) {
        return Ok(());
    }
    let fix = match Case::Lower.fix(name) {
        Some(fixed) => format!("name it `{fixed}`"),
        None => "start it with a letter".to_owned(),
    };
    Err(format!(
        "declares {what} `{name}`{owner}, which is not {}; {fix}",
        Case::Lower.label()
    ))
}

/// Enters `name`, declared as `what`, into the plugin's one namespace.
fn claim(
    names: &mut BTreeMap<String, &'static str>,
    name: &str,
    what: &'static str,
) -> Result<(), String> {
    match names.insert(name.to_owned(), what) {
        None => Ok(()),
        Some(other) if other == what => Err(format!("declares {what} `{name}` twice")),
        Some(other) => Err(format!(
            "declares `{name}` as both {} and {}; a plugin's kinds, actions, withables, handle \
             types, enums and structs share one namespace",
            article(other),
            article(what)
        )),
    }
}

/// Where a manifest writes a type, which decides what it may be (§16.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Site {
    /// A `[[handle.field]]`.
    HandleField,
    /// A `[[struct.field]]`.
    StructField,
    /// A worker kind's `[[kind.reply]]`.
    ReplyField,
    /// An `[[action.param]]` or a `[[withable.param]]`.
    Param,
    /// An action's `returns`.
    Returns,
    /// A `[[kind.setting]]`.
    KindSetting,
    /// A `[[config.setting]]`.
    ConfigSetting,
    /// A `[[kind.slot.param]]`.
    SlotParam,
}

impl Site {
    /// Whether a type here may be `enum` with `values`, the one-off words of one key.
    fn takes_words(self) -> bool {
        matches!(self, Self::Param | Self::KindSetting | Self::ConfigSetting)
    }

    /// Whether a value here is read at load, when no `time.Time` exists: a setting's.
    fn reads_at_load(self) -> bool {
        matches!(self, Self::KindSetting | Self::ConfigSetting)
    }

    /// Why a struct the plugin declares is no type here, if it is not.
    fn refuses_structs(self) -> Option<&'static str> {
        match self {
            Self::ConfigSetting => {
                Some("a plugin's settings file imports nothing, so no struct can be written there")
            }
            Self::HandleField
            | Self::StructField
            | Self::ReplyField
            | Self::Param
            | Self::Returns
            | Self::KindSetting
            | Self::SlotParam => None,
        }
    }
}

/// The types a manifest declares, which its tables name bare: its handle types, enums and
/// structs, each known by name before its table is read.
struct Types<'a> {
    /// The plugin's install name, whose types these are.
    install: &'a str,
    /// Every handle type's name.
    handle_names: BTreeSet<&'a str>,
    /// Every struct's name.
    struct_names: BTreeSet<&'a str>,
    /// The handle types read so far, by name.
    handles: BTreeMap<String, HandleSchema>,
    /// The enums read so far, by name.
    enums: BTreeMap<String, Arc<EnumType>>,
    /// The plugin's structs, once all are read: empty while their own fields are, which name
    /// one another by reference.
    table: StructTable,
}

impl Types<'_> {
    /// The type `name` names, if it is a declared handle type.
    fn handle(&self, name: &str) -> Option<Type> {
        self.handles.contains_key(name).then(|| Type::Handle {
            install: self.install.to_owned(),
            name: name.to_owned(),
        })
    }

    /// What declares type `name`, if the manifest does: `handle type`, `enum` or `struct`.
    fn kind_of(&self, name: &str) -> Option<&'static str> {
        if self.handle_names.contains(name) {
            Some("handle type")
        } else if self.enums.contains_key(name) {
            Some("enum")
        } else if self.struct_names.contains(name) {
            Some("struct")
        } else {
            None
        }
    }

    /// Whether type `ty` names one of the plugin's enums or structs, bare or as the item of a
    /// `list[…]`, however deep, or the value of a `map[str, …]`, optional or not.
    fn names_value(&self, ty: &str) -> bool {
        let mut word = ty.trim_end_matches('?');
        while let Some((_, inner)) = word.strip_suffix(']').and_then(|t| t.split_once('[')) {
            word = inner.rsplit(',').next().unwrap_or(inner).trim();
        }
        self.enums.contains_key(word) || self.struct_names.contains(word)
    }

    /// The declared type `word` names at `site`, written there as `written`: `word` itself,
    /// or `list[word]` when `in_list`. One of the plugin's enums, or one of its structs where
    /// the site takes one, a reference to it where it is a struct's field; `None` when `word`
    /// names neither, nor a handle type written where a struct's field is.
    fn value(
        &self,
        word: &str,
        site: Site,
        written: &str,
        in_list: bool,
    ) -> Option<Result<ValueType, String>> {
        if let Some(members) = self.enums.get(word) {
            return Some(Ok(ValueType::DeclaredEnum(Arc::clone(members))));
        }
        if self.struct_names.contains(word) {
            let noun = if in_list {
                "a list of structs"
            } else {
                "a struct"
            };
            if let Some(why) = site.refuses_structs() {
                return Some(Err(format!("type `{written}`, {noun}; {why}")));
            }
            if site == Site::StructField {
                return Some(Ok(ValueType::StructRef {
                    install: self.install.to_owned(),
                    name: word.to_owned(),
                }));
            }
            let of = self.table.struct_type(word)?;
            if site == Site::ReplyField {
                if let Some(path) = of.find_field(&|field, _| field.secret) {
                    return Some(Err(format!(
                        "type `{written}`, whose field `{path}` is secret; a reply is the \
                         agent's answer, never a credential"
                    )));
                }
            }
            return Some(Ok(ValueType::PluginStruct(of)));
        }
        if site == Site::StructField && self.handle_names.contains(word) {
            let noun = if in_list {
                "a list of handles"
            } else {
                "a handle type"
            };
            return Some(Err(format!(
                "type `{written}`, {noun}; a struct's field is never a handle"
            )));
        }
        None
    }

    /// ` or a type it declares (Issue, Priority, Workspace)`: the tail of a fault listing
    /// what a `type` at `site` may be, naming each declared type the site takes. A plugin that
    /// declares no enum or struct lists only its handle types, where a parameter or what an
    /// action returns is, ` or a handle type it declares (Card, Pull_Request)`; nothing when it
    /// lists none.
    fn listed(&self, site: Site) -> String {
        if self.enums.is_empty() && self.struct_names.is_empty() {
            if !matches!(site, Site::Param | Site::Returns) || self.handle_names.is_empty() {
                return String::new();
            }
            let names: Vec<&str> = self.handle_names.iter().copied().collect();
            return format!(" or a handle type it declares ({})", names.join(", "));
        }
        let mut names: BTreeSet<&str> = self.enums.keys().map(String::as_str).collect();
        if site.refuses_structs().is_none() {
            names.extend(self.struct_names.iter().copied());
        }
        if matches!(site, Site::Param | Site::SlotParam | Site::Returns) {
            names.extend(self.handle_names.iter().copied());
        }
        if names.is_empty() {
            return String::new();
        }
        let names: Vec<&str> = names.into_iter().collect();
        format!(" or a type it declares ({})", names.join(", "))
    }
}

/// One `[[enum]]`'s members, in the order it lists them.
fn read_enum(decl: &EnumDecl) -> Result<Vec<String>, String> {
    let name = &decl.name;
    if decl.values.is_empty() {
        return Err(format!(
            "declares enum `{name}` with no `values`; an enum lists its members"
        ));
    }
    let owner = format!(" on enum `{name}`");
    for (i, member) in decl.values.iter().enumerate() {
        declared("member", member, &owner)?;
        if let Some(fault) = ada_case_fault(member) {
            return Err(format!("declares member `{member}`{owner}, {fault}"));
        }
        if decl.values[..i].contains(member) {
            return Err(format!("declares member `{member}`{owner} twice"));
        }
    }
    Ok(decl.values.clone())
}

/// The refusal of the first of `structs` that reaches itself through fields that are bare
/// structs, with no `?` or `list` on the way, if one does: no finite value of it exists, so a
/// literal of it could never be written, nor a value of it read. The path is its fields' names,
/// `parent.parent`.
fn bare_cycle(structs: &[StructSchema]) -> Option<String> {
    fn reaches<'s>(
        target: &str,
        at: &'s StructSchema,
        by_name: &BTreeMap<&str, &'s StructSchema>,
        seen: &mut BTreeSet<&'s str>,
        path: &mut Vec<&'s str>,
    ) -> bool {
        for field in &at.fields {
            let ValueType::StructRef { name, .. } = &field.ty else {
                continue;
            };
            path.push(&field.name);
            if name == target {
                return true;
            }
            if let Some(next) = by_name.get(name.as_str()) {
                if seen.insert(&next.name) && reaches(target, next, by_name, seen, path) {
                    return true;
                }
            }
            path.pop();
        }
        false
    }

    let by_name: BTreeMap<&str, &StructSchema> =
        structs.iter().map(|of| (of.name.as_str(), of)).collect();
    structs.iter().find_map(|start| {
        let mut path = Vec::new();
        reaches(
            &start.name,
            start,
            &by_name,
            &mut BTreeSet::new(),
            &mut path,
        )
        .then(|| {
            format!(
                "declares struct `{}` that reaches itself through `{}` with no `?` or `list` on \
                 the way; no finite value of it exists: make a field of the cycle `T?` or \
                 `list[T]`",
                start.name,
                path.join(".")
            )
        })
    })
}

/// One `[[struct]]`'s fields, in the order it declares them, each typed against the enums
/// `types` holds, a field that names a struct holding a reference to it.
fn read_struct(decl: &StructDecl, types: &Types<'_>) -> Result<StructSchema, String> {
    let name = &decl.name;
    if decl.field.is_empty() {
        return Err(format!(
            "declares struct `{name}` with no `[[struct.field]]`; a struct declares its fields"
        ));
    }
    let owner = format!(" on struct `{name}`");
    let mut fields: Vec<StructField> = Vec::with_capacity(decl.field.len());
    for field in &decl.field {
        lower_snake("field", &field.name, &owner)?;
        if fields.iter().any(|f| f.name == field.name) {
            return Err(format!("declares field `{}`{owner} twice", field.name));
        }
        let ty = value_type(&field.ty, None, Site::StructField, types)
            .map_err(|problem| format!("declares field `{}`{owner} with {problem}", field.name))?;
        let text = match &ty {
            ValueType::Optional(item, _) => item,
            ty => ty,
        };
        if field.secret && !matches!(text, ValueType::Str(_)) {
            return Err(format!(
                "declares field `{}`{owner} with `secret`, but its type is not `str`; only a \
                 str field is secret",
                field.name
            ));
        }
        if field.default.is_some() && ty.names_struct() {
            return Err(format!(
                "declares field `{}`{owner} with a `default`, but its type `{}` holds a struct; \
                 a field that holds a struct has no default, and an optional one is `nil` when \
                 a literal leaves it out",
                field.name, field.ty
            ));
        }
        let default = match &field.default {
            // A literal that leaves out an optional field holds `nil` there.
            None if matches!(ty, ValueType::Optional(..)) => Some(Value::Nil),
            None => None,
            Some(default) => Some(default_value(default, &ty).ok_or_else(|| {
                format!(
                    "declares field `{}`{owner} with a `default` that is not of type `{}`",
                    field.name, field.ty
                )
            })?),
        };
        fields.push(StructField {
            name: field.name.clone(),
            ty,
            default,
            secret: field.secret,
        });
    }
    Ok(StructSchema {
        install: types.install.to_owned(),
        name: name.clone(),
        fields,
    })
}

/// One `[[handle]]`'s fields, each typed against the enums `types` holds.
fn read_handle(decl: &HandleDecl, types: &Types<'_>) -> Result<HandleSchema, String> {
    let owner = format!(" on handle `{}`", decl.name);
    let mut fields = BTreeMap::new();
    for field in &decl.field {
        declared("field", &field.name, &owner)?;
        if HANDLE_CORE.contains(&field.name.as_str()) {
            return Err(format!(
                "declares field `{}`{owner}, which every handle has; a handle type declares \
                 only the fields beyond {}",
                field.name,
                HANDLE_CORE.join(" and ")
            ));
        }
        let ty = value_type(&field.ty, None, Site::HandleField, types)
            .map_err(|problem| format!("declares field `{}`{owner} with {problem}", field.name))?;
        if fields.insert(field.name.clone(), ty).is_some() {
            return Err(format!("declares field `{}`{owner} twice", field.name));
        }
    }
    Ok(HandleSchema { fields })
}

/// One `[[kind]]`'s schema, and whether it is a worker.
fn read_kind(decl: &KindDecl, types: &Types<'_>) -> Result<(KindSchema, bool), String> {
    let name = &decl.name;
    let owner = format!(" on kind `{name}`");
    let worker = match decl.role.as_str() {
        "trigger" => false,
        "worker" => true,
        other => {
            return Err(format!(
                "declares kind `{name}` with role `{other}`; a kind's role is `trigger` or \
                 `worker`"
            ))
        }
    };
    if worker && decl.claims {
        return Err(format!(
            "declares worker kind `{name}` with `claims`; only a trigger kind claims work"
        ));
    }
    if worker && !decl.slot.is_empty() {
        return Err(format!(
            "declares a slot on worker kind `{name}`; only a trigger kind has slots"
        ));
    }
    if !worker && !decl.reply.is_empty() {
        return Err(format!(
            "declares a reply field on trigger kind `{name}`; only a worker kind replies"
        ));
    }

    let reserved = schema::service_reserved();
    let service_key = |key: &str| -> Result<(), String> {
        if !worker && reserved.key(key).is_some() {
            Err(format!(
                "declares `{key}`{owner}, a key every service has (reference §10.2); a trigger \
             kind cannot redeclare it"
            ))
        } else {
            Ok(())
        }
    };
    let mut keys: Vec<Key> = Vec::with_capacity(decl.setting.len() + decl.slot.len());
    let mut take = |key: Key| -> Result<(), String> {
        if keys.iter().any(|k| k.name == key.name) {
            return Err(format!("declares `{}`{owner} twice", key.name));
        }
        keys.push(key);
        Ok(())
    };
    for setting in &decl.setting {
        let key = read_setting(setting, "setting", &owner, Site::KindSetting, types)?;
        if key.name.starts_with("on_") {
            return Err(format!(
                "declares setting `{}`{owner}, which starts `on_`; a name starting `on_` is a \
                 slot, declared as `[[kind.slot]]`",
                key.name
            ));
        }
        service_key(&key.name)?;
        take(key)?;
    }
    let mut on_run = None;
    // The handle type the kind's slots are passed, fixed by the first that passes one.
    let mut item: Option<(Type, &str)> = None;
    // The values the kind's slots are passed, fixed by the first slot.
    let mut slot_values: Option<(SlotValues, &str)> = None;
    for slot in &decl.slot {
        let (timing, params, values) = read_slot(slot, decl.claims, types, &owner)?;
        let passed = params
            .iter()
            .find(|param| matches!(param.ty, Type::Handle { .. }));
        if let Some(passed) = passed {
            match &item {
                Some((first, by)) if *first != passed.ty => {
                    return Err(format!(
                        "declares slot `{}`{owner} passed {}, and slot `{by}` passed {first}; \
                         every slot of a kind is passed its one item",
                        slot.name, passed.ty
                    ))
                }
                Some(_) => {}
                None => item = Some((passed.ty.clone(), &slot.name)),
            }
        }
        match &slot_values {
            Some((first, by)) if *first != values => {
                return Err(format!(
                    "declares slot `{}`{owner} passed {}, and slot `{by}` passed {}; every slot \
                     of a kind is passed the same values",
                    slot.name,
                    shown_values(&values),
                    shown_values(first)
                ))
            }
            Some(_) => {}
            None => slot_values = Some((values, &slot.name)),
        }
        if timing == Timing::Run {
            if on_run.replace(params).is_some() {
                return Err(format!("declares `on_run`{owner} twice"));
            }
            continue;
        }
        service_key(&slot.name)?;
        take(Key::new(
            &slot.name,
            ValueType::Slot(SlotSig::new(timing, params)),
        ))?;
    }
    let on_run = match (worker, on_run) {
        (true, _) => Vec::new(),
        (false, Some(params)) => params,
        (false, None) => {
            return Err(format!(
                "declares trigger kind `{name}` with no `on_run` slot; a trigger kind declares \
                 the signature of each run slot, `on_run` included"
            ))
        }
    };
    let mut reply = BTreeMap::new();
    for field in &decl.reply {
        declared("reply field", &field.name, &owner)?;
        let reserved = match field.name.as_str() {
            "value" => Some(
                "which every reply has: the plugin's answer; a worker kind declares only the \
                 fields beyond it",
            ),
            "duration" => Some("which afkd reads off the agent: what its sends took this run"),
            "error" | "ok" => Some("which no reply has: a failed call is the call's Err"),
            "text" => Some("which no reply has: a reply's answer is its value"),
            _ => None,
        };
        if let Some(reason) = reserved {
            return Err(format!(
                "declares reply field `{}`{owner}, {reason}",
                field.name
            ));
        }
        let ty = value_type(&field.ty, None, Site::ReplyField, types).map_err(|problem| {
            format!(
                "declares reply field `{}`{owner} with {problem}",
                field.name
            )
        })?;
        if reply.insert(field.name.clone(), ty).is_some() {
            return Err(format!(
                "declares reply field `{}`{owner} twice",
                field.name
            ));
        }
    }
    Ok((
        KindSchema {
            settings: Schema::new(keys),
            on_run,
            claims: decl.claims,
            reply,
            slot_values: slot_values.map_or_default(|(values, _)| values),
        },
        worker,
    ))
}

/// The values a slot is passed between the run and the item, each by its manifest name, in
/// order: the plugin's enums and structs its parameters name.
type SlotValues = Vec<(String, ValueType)>;

/// `(workspace: tracker.Workspace)`, or `none`: slot values as a fault shows them.
fn shown_values(values: &SlotValues) -> String {
    if values.is_empty() {
        return "none".to_owned();
    }
    let shown: Vec<String> = values
        .iter()
        .map(|(name, ty)| {
            let ty = ty.ty().unwrap_or(Type::Unknown);
            SlotParam::new(name, ty).shown()
        })
        .collect();
    format!("({})", shown.join(", "))
}

/// One `[[kind.slot]]` of a kind that `claims` work or not: when it runs, its parameters,
/// held to what afkd passes a slot run then (reference §10.3, §11.9), and the values among
/// them. `owner` is `" on kind `card`"`.
fn read_slot(
    slot: &SlotDecl,
    claims: bool,
    types: &Types<'_>,
    owner: &str,
) -> Result<(Timing, Vec<SlotParam>, SlotValues), String> {
    let name = &slot.name;
    declared("slot", name, owner)?;
    if !name.starts_with("on_") {
        return Err(format!(
            "declares slot `{name}`{owner}, which does not start `on_`; every slot does"
        ));
    }
    let timing = match (name == "on_run", slot.when.as_deref()) {
        (true, None) => Timing::Run,
        (true, Some(_)) => {
            return Err(format!(
                "declares slot `on_run`{owner} with a `when`; `on_run` is the run itself"
            ))
        }
        (false, Some("pre")) => Timing::PreRun,
        (false, Some("post")) => Timing::PostRun,
        (false, when) => {
            let written = match when {
                Some(other) => format!("`when = \"{other}\"`"),
                None => "no `when`".to_owned(),
            };
            return Err(format!(
                "declares slot `{name}`{owner} with {written}; a slot other than `on_run` runs \
                 `\"pre\"` or `\"post\"` the run"
            ));
        }
    };
    let param_owner = format!(" on slot `{name}`{owner}");
    let mut params: Vec<SlotParam> = Vec::with_capacity(slot.param.len());
    // Where each of the slot's values is among its parameters.
    let mut values: Vec<(usize, String, ValueType)> = Vec::new();
    for param in &slot.param {
        param_name(&param.name, &param_owner)?;
        if params.iter().any(|p| p.name == param.name) {
            return Err(format!(
                "declares parameter `{}`{param_owner} twice",
                param.name
            ));
        }
        let ty = match param.ty.as_str() {
            "afkd.Run" => Type::Run,
            "afkd.Outcome" => Type::Outcome,
            other
                if other.strip_suffix('?').is_some_and(|ty| {
                    matches!(ty, "afkd.Run" | "afkd.Outcome") || types.handle(ty).is_some()
                }) =>
            {
                return Err(format!(
                    "declares parameter `{}`{param_owner} with type `{other}`; afkd always \
                     passes a slot its run, its outcome and its item, so none of them is \
                     optional",
                    param.name
                ))
            }
            other if types.names_value(other) => {
                let value = value_type(other, None, Site::SlotParam, types).map_err(|problem| {
                    format!(
                        "declares parameter `{}`{param_owner} with {problem}",
                        param.name
                    )
                })?;
                let ty = value.ty().unwrap_or(Type::Unknown);
                values.push((params.len(), param.name.clone(), value));
                ty
            }
            other => types.handle(other).ok_or_else(|| {
                format!(
                    "declares parameter `{}`{param_owner} with type `{other}`; a slot parameter \
                     is afkd.Run, afkd.Outcome{}",
                    param.name,
                    match types.listed(Site::SlotParam) {
                        listed if !listed.is_empty() => listed,
                        _ if types.handle_names.is_empty() => {
                            ", or a handle type it declares, and it declares none".to_owned()
                        }
                        _ => {
                            let names: Vec<&str> = types.handle_names.iter().copied().collect();
                            format!(" or a handle type it declares ({})", names.join(", "))
                        }
                    }
                )
            })?,
        };
        params.push(SlotParam::new(&param.name, ty));
    }

    // A slot's values come right after the run, or first where no run is passed yet.
    let first_value = usize::from(timing != Timing::PreRun);
    let placed = values
        .iter()
        .enumerate()
        .all(|(n, (at, ..))| *at == first_value + n);
    if !placed {
        let taking = SlotSig::new(timing, params).shown();
        let place = if timing == Timing::PreRun {
            "first, before its item"
        } else {
            "after the run and before its item"
        };
        return Err(format!(
            "declares slot `{name}`{owner} taking {taking}; afkd passes a slot its values {place}"
        ));
    }
    // What afkd passes, by position (reference §10.3), the item, when the kind claims one,
    // standing in as `Unknown` for whatever its handle type is. The values are set aside.
    let by_place: Vec<&SlotParam> = params
        .iter()
        .enumerate()
        .filter(|(at, _)| !values.iter().any(|(value_at, ..)| value_at == at))
        .map(|(_, param)| param)
        .collect();
    let want = schema::hook_params(timing, claims.then_some(Type::Unknown));
    let fits = |ty: &Type, want: &Type| match want {
        Type::Unknown => matches!(ty, Type::Handle { .. }),
        want => ty == want,
    };
    let shaped =
        by_place.len() == want.len() && by_place.iter().zip(&want).all(|(p, w)| fits(&p.ty, &w.ty));
    if !shaped {
        let wanted: Vec<String> = want
            .iter()
            .map(|param| match &param.ty {
                Type::Unknown => "its item's handle".to_owned(),
                ty => ty.to_string(),
            })
            .collect();
        let when = match timing {
            Timing::Run => "`on_run`",
            Timing::PostRun => "a slot run after the run",
            _ => "a slot run before the run",
        };
        let kind = if claims {
            "a claiming kind"
        } else {
            "a kind that claims nothing"
        };
        let taking = if params.is_empty() {
            "no parameters".to_owned()
        } else {
            SlotSig::new(timing, params).shown()
        };
        let passes = match (timing, claims) {
            (Timing::PreRun, true) => format!(
                "afkd passes {when} of {kind} ({}), and no run: none exists yet",
                wanted.join(", ")
            ),
            (Timing::PreRun, false) => {
                format!("afkd passes no parameters to {when} of {kind}: no run exists yet")
            }
            _ => format!("afkd passes {when} of {kind} ({})", wanted.join(", ")),
        };
        return Err(format!(
            "declares slot `{name}`{owner} taking {taking}; {passes}"
        ));
    }
    let values = values
        .into_iter()
        .map(|(_, name, value)| (name, value))
        .collect();
    Ok((timing, params, values))
}

/// Holds parameter `name` to the rules a declared name follows, and to no reserved word at
/// all (§2.5): a config writes it as a local. `owner` names where it is declared.
fn param_name(name: &str, owner: &str) -> Result<(), String> {
    declared("parameter", name, owner)?;
    if is_reserved_word(name) {
        return Err(format!(
            "declares parameter `{name}`{owner}, which is a reserved word; a parameter cannot \
             use one"
        ));
    }
    Ok(())
}

/// One `[[action]]`'s or `[[withable]]`'s parameters, held to §8.1's order: required
/// positionals, then defaulted ones, then the named-only ones. A handle param may sit at any
/// place in that order, as any parameter: a handle the config passes, or `nil` too when it is
/// optional, `Issue?`. So may a run param, `afkd.Run` or `afkd.Run?`: the run the calling slot
/// was passed, which no setting, field or `returns` takes. An action's `returns` names any
/// type a parameter takes but `enum` and `afkd.Run`, or a handle type the manifest declares,
/// optional or a list of one; a withable returns an `afkd.Scope`, so it names none.
fn read_call(decl: &CallDecl, what: &str, types: &Types<'_>) -> Result<CallSchema, String> {
    let returns = match &decl.returns {
        None => None,
        Some(_) if what == "withable" => {
            return Err(format!(
                "declares withable `{}` with `returns`; only an action returns a handle",
                decl.name
            ))
        }
        Some(name) => Some(read_returns(decl, name, what, types)?),
    };
    let owner = format!(" on {what} `{}`", decl.name);
    let mut params: Vec<ParamSchema> = Vec::with_capacity(decl.param.len());
    for param in &decl.param {
        param_name(&param.name, &owner)?;
        if param.jitter {
            return Err(format!(
                "declares parameter `{}`{owner} with `jitter`; only a setting takes a \
                 jitter range",
                param.name
            ));
        }
        if params.iter().any(|p| p.name == param.name) {
            return Err(format!("declares parameter `{}`{owner} twice", param.name));
        }
        // An optional handle, `Issue?`, is a handle parameter that takes `nil` too.
        let handle = types.handle(&param.ty).or_else(|| {
            let handle = param.ty.strip_suffix('?').and_then(|ty| types.handle(ty))?;
            Some(Type::optional(handle))
        });
        let passed = match param.ty.as_str() {
            "afkd.Run" => Some(ParamType::Run(Type::Run)),
            "afkd.Run?" => Some(ParamType::Run(Type::optional(Type::Run))),
            _ => handle.map(ParamType::Handle),
        };
        let schema = if let Some(ty) = passed {
            passed_param(param, ty, &owner)?
        } else {
            let key = typed(param, Site::Param, types).map_err(|problem| {
                format!("declares parameter `{}`{owner} with {problem}", param.name)
            })?;
            ParamSchema {
                name: key.name,
                ty: ParamType::Value(key.ty),
                named_only: param.named_only,
                required: key.required,
                default: key.default,
            }
        };
        positional_order(&schema, &params, &owner)?;
        params.push(schema);
    }
    Ok(CallSchema { params, returns })
}

/// What `what` `decl` returns, written `name`: a handle type the manifest declares, optional
/// or a `list[…]` of one, or any type a parameter takes but `enum`, which an action has no
/// `values` for.
fn read_returns(
    decl: &CallDecl,
    name: &str,
    what: &str,
    types: &Types<'_>,
) -> Result<ParamType, String> {
    if let Some(handle) = types.handle(name) {
        return Ok(ParamType::Handle(handle));
    }
    if let Some(handle) = name.strip_suffix('?').and_then(|ty| types.handle(ty)) {
        return Ok(ParamType::Handle(Type::optional(handle)));
    }
    let item = name.strip_suffix(']').and_then(|t| t.strip_prefix("list["));
    if let Some(handle) = item.and_then(|item| types.handle(item)) {
        return Ok(ParamType::Handle(Type::List(Box::new(handle))));
    }
    value_type(name, None, Site::Returns, types)
        .map(ParamType::Value)
        .map_err(|problem| format!("declares {what} `{}` returning {problem}", decl.name))
}

/// `param`, typed as `ty`, a handle or a run: a parameter as any other, but with no `default`
/// or `values`, since its argument is a handle the config passes, or the run its slot was
/// passed.
fn passed_param(param: &SettingDecl, ty: ParamType, owner: &str) -> Result<ParamSchema, String> {
    let name = &param.name;
    let problem = if param.default.is_some() {
        Some("with a `default`")
    } else if param.values.is_some() {
        Some("with `values`")
    } else {
        None
    };
    if let Some(problem) = problem {
        let (noun, argument) = match ty {
            ParamType::Run(_) => ("run", "the run its slot was passed"),
            _ => ("handle", "a handle the config passes"),
        };
        return Err(format!(
            "declares {noun} parameter `{name}`{owner} {problem}; a {noun} parameter takes no \
             `default` or `values`: its argument is {argument}"
        ));
    }
    Ok(ParamSchema {
        name: name.clone(),
        ty,
        named_only: param.named_only,
        required: param.required,
        default: None,
    })
}

/// Holds `param` to §8.1's order after the parameters `before` it: a positional one is
/// required or defaulted, comes before every named-only one, and a required one before
/// every defaulted one.
fn positional_order(
    param: &ParamSchema,
    before: &[ParamSchema],
    owner: &str,
) -> Result<(), String> {
    if param.named_only {
        return Ok(());
    }
    let name = &param.name;
    if !param.required && param.default.is_none() {
        return Err(format!(
            "declares positional parameter `{name}`{owner} with neither `required` nor a \
             `default`; only a named-only parameter may be optional"
        ));
    }
    if let Some(named) = before.iter().find(|p| p.named_only) {
        return Err(format!(
            "declares positional parameter `{name}`{owner} after named-only parameter `{}`; \
             named-only parameters come last",
            named.name
        ));
    }
    if param.required {
        if let Some(defaulted) = before.iter().find(|p| p.default.is_some()) {
            return Err(format!(
                "declares required parameter `{name}`{owner} after defaulted parameter `{}`; \
                 required positionals come first",
                defaulted.name
            ));
        }
    }
    Ok(())
}

/// One `[[kind.setting]]` or `[[config.setting]]` as a [`Key`], written at `site`. `what` and
/// `owner` name it in a fault.
fn read_setting(
    decl: &SettingDecl,
    what: &str,
    owner: &str,
    site: Site,
    types: &Types<'_>,
) -> Result<Key, String> {
    declared(what, &decl.name, owner)?;
    let key = typed(decl, site, types)
        .map_err(|problem| format!("declares {what} `{}`{owner} with {problem}", decl.name))?;
    if decl.named_only {
        return Err(format!(
            "declares {what} `{}`{owner} with `named_only`; only a parameter is named-only",
            decl.name
        ));
    }
    if decl.jitter {
        if key.ty != ValueType::Duration {
            return Err(format!(
                "declares {what} `{}`{owner} with `jitter`, but its type is not `duration`",
                decl.name
            ));
        }
        return Ok(key.jitter());
    }
    Ok(key)
}

/// A setting's or param's type, `required` and `default` as a [`Key`], written at `site`, or
/// the clause its caller hangs off `declares … with`.
fn typed(decl: &SettingDecl, site: Site, types: &Types<'_>) -> Result<Key, String> {
    let ty = value_type(&decl.ty, decl.values.as_deref(), site, types)?;
    let mut key = Key::new(&decl.name, ty);
    match (&decl.default, decl.required) {
        (Some(_), true) => {
            return Err("both `required` and a `default`; a required key has no default".into())
        }
        (Some(default), false) => {
            let value = default_value(default, &key.ty)
                .ok_or_else(|| format!("a `default` that is not of type `{}`", decl.ty))?;
            key = key.default(value);
        }
        (None, true) => key = key.required(),
        (None, false) => {}
    }
    Ok(key)
}

/// The [`ValueType`] a setting's `ty` spells, with the enum words `values`, where the manifest
/// declares no type of its own: an agent kind's (§9.2).
fn setting_type(ty: &str, values: Option<&[String]>) -> Result<ValueType, String> {
    let none = Types {
        install: "",
        handle_names: BTreeSet::new(),
        struct_names: BTreeSet::new(),
        handles: BTreeMap::new(),
        enums: BTreeMap::new(),
        table: StructTable::default(),
    };
    value_type(ty, values, Site::KindSetting, &none)
}

/// The [`ValueType`] `written` spells at `site`, with the enum words `values`: a scalar, `time`
/// where a value is not read at load, `enum` where the site takes one-off words, one of the
/// plugin's enums or structs where the site takes it, or a `list[…]` of any of them or a
/// `map[str, …]` of a scalar or an enum, each of them optional by one trailing `?`. The fault
/// listing what a type may be names the declared types the site takes ([`Types::listed`]).
fn value_type(
    written: &str,
    values: Option<&[String]>,
    site: Site,
    types: &Types<'_>,
) -> Result<ValueType, String> {
    // A trailing `?` makes the whole type optional, once.
    let (ty, optional) = match written.strip_suffix('?') {
        Some(inner) if inner.ends_with('?') => {
            return Err(format!(
                "type `{written}`; a type is optional once: write `{}?`",
                inner.trim_end_matches('?')
            ))
        }
        Some(inner) => (inner, true),
        None => (written, false),
    };
    let read = bare_type(ty, written, values, site, types)?;
    if site.reads_at_load() {
        if let Some(why) = time_in(&read, written) {
            return Err(format!(
                "{why}; a setting is read at load, when no time.Time exists"
            ));
        }
    }
    Ok(if optional {
        let checked = Type::optional(read.checked());
        ValueType::Optional(Box::new(read), checked)
    } else {
        read
    })
}

/// How the type written `written`, read as `ty`, holds a time, as the fault refusing it says:
/// ``type `time?` `` for a time itself, optional or an item, and ``type `Workspace`, whose
/// field `owner.due` holds a time`` for a struct's field, at any depth. `None` when it holds
/// none.
fn time_in(ty: &ValueType, written: &str) -> Option<String> {
    fn is_time(ty: &ValueType) -> bool {
        match ty {
            ValueType::Time => true,
            ValueType::List(item) | ValueType::Map(item, _) | ValueType::Optional(item, _) => {
                is_time(item)
            }
            _ => false,
        }
    }
    if is_time(ty) {
        return Some(format!("type `{written}`"));
    }
    let path = ty.held_struct()?.find_field(&|_, ty| is_time(ty))?;
    Some(format!(
        "type `{written}`, whose field `{path}` holds a time"
    ))
}

/// The [`ValueType`] `ty`, a type with no trailing `?`, spells at `site` as [`value_type`]
/// reads it; each fault names the type as `written`.
fn bare_type(
    ty: &str,
    written: &str,
    values: Option<&[String]>,
    site: Site,
    types: &Types<'_>,
) -> Result<ValueType, String> {
    let (outer, inner) = match ty.strip_suffix(']').and_then(|t| t.split_once('[')) {
        Some((outer, inner)) => (outer, Some(inner)),
        None => (ty, None),
    };
    // A word the loader recognises, the text type's or a container type's before words in
    // brackets, is the unknown type any misspelling is, ahead of what else is wrong, and the
    // hint writes the type it means, every recognised word in it written as the language does
    // and a map's lone type keyed by `str`.
    let item = |word: &str| {
        RETIRED_ITEM_TYPES
            .iter()
            .find(|(written, _)| *written == word)
            .map(|(_, meant)| *meant)
    };
    let parts: Vec<&str> =
        inner.map_or_else(Vec::new, |inner| inner.split(',').map(str::trim).collect());
    let meant = match inner {
        _ if outer == RETIRED_STR => Some("str".to_owned()),
        Some(inner)
            if !inner.contains('[') && (item(outer).is_some() || parts.contains(&RETIRED_STR)) =>
        {
            let outer = item(outer).unwrap_or(outer);
            let mut parts: Vec<&str> = parts
                .iter()
                .map(|part| if *part == RETIRED_STR { "str" } else { part })
                .collect();
            if outer == "map" && parts.len() == 1 {
                parts.insert(0, "str");
            }
            Some(format!("{outer}[{}]", parts.join(", ")))
        }
        _ => None,
    };
    let scalar = |word: &str| -> Option<ValueType> {
        Some(match word {
            "int" => ValueType::Int {
                min: i64::MIN,
                max: i64::MAX,
            },
            "float" => ValueType::Float,
            "bool" => ValueType::Bool,
            "str" => ValueType::string(),
            "duration" => ValueType::Duration,
            "time" => ValueType::Time,
            _ => return None,
        })
    };
    let words = site.takes_words();
    let unknown = || {
        let mut takes = TYPES.to_owned();
        if !words {
            takes = takes.replace(", enum", "");
        }
        if site.reads_at_load() {
            takes = takes.replace(", time", "");
        }
        let listed = types.listed(site);
        if !listed.is_empty() {
            takes = takes.replace(" or T?", ", T?") + &listed;
        }
        format!("type `{written}`; a type is {takes}")
    };
    if let Some(meant) = meant {
        return Err(format!("{}; write `{meant}`", unknown()));
    }
    let enum_of = |values: Option<&[String]>| -> Result<ValueType, String> {
        let words = values.unwrap_or_default();
        if words.is_empty() {
            return Err(format!(
                "type `{written}` and no `values`; an enum lists its words"
            ));
        }
        for (i, word) in words.iter().enumerate() {
            if !is_identifier(word) {
                return Err(format!(
                    "enum word `{word}`, which is not an identifier; a config writes it bare"
                ));
            }
            if let Some(fault) = ada_case_fault(word) {
                return Err(format!("enum word `{word}`, {fault}"));
            }
            if words[..i].contains(word) {
                return Err(format!("enum word `{word}` listed twice"));
            }
        }
        Ok(ValueType::Enum(words.to_vec()))
    };
    let is_enum = outer == "enum" || (outer == "list" && inner == Some("enum"));
    if values.is_some() && !(words && is_enum) {
        let named = inner.unwrap_or(outer);
        if types.enums.contains_key(named) {
            return Err(format!(
                "`values`, but its type `{written}` is not `enum`; a declared enum's members \
                 are its `[[enum]]`'s `values`"
            ));
        }
        return Err(format!("`values`, but its type `{written}` is not an enum"));
    }
    match (outer, inner) {
        ("enum", None) if words => enum_of(values),
        ("list", Some("enum")) if words => Ok(ValueType::list(enum_of(values)?)),
        // A list holds a list wherever a type is written; its item is read as a type there.
        ("list", Some(item)) if item.starts_with("list[") => Ok(ValueType::list(bare_type(
            item, written, None, site, types,
        )?)),
        ("list", Some(item)) => match scalar(item) {
            Some(item) => Ok(ValueType::list(item)),
            None => match types.value(item, site, written, true) {
                Some(item) => Ok(ValueType::list(item?)),
                None => Err(unknown()),
            },
        },
        ("map", Some(inner)) => {
            let Some((key, item)) = inner.split_once(',') else {
                return Err(format!(
                    "type `{written}`; a map's type names its key and its value: write \
                     `map[str, {inner}]`"
                ));
            };
            let item = item.trim();
            if key.trim() != "str" {
                return Err(format!(
                    "type `{written}`; a plugin's map is keyed by str: write `map[str, {item}]`"
                ));
            }
            let item = match scalar(item) {
                Some(item) => item,
                None if types.struct_names.contains(item) => {
                    return Err(format!(
                        "type `{written}`; a map's values are scalars or an enum's members"
                    ))
                }
                None => match types.value(item, site, written, false) {
                    Some(item) => item?,
                    None => return Err(unknown()),
                },
            };
            Ok(ValueType::Map(Box::new(item), MapKeys::Any))
        }
        (word, None) => match scalar(word) {
            Some(scalar) => Ok(scalar),
            None => types
                .value(word, site, written, false)
                .unwrap_or_else(|| Err(unknown())),
        },
        _ => Err(unknown()),
    }
}

/// `default` as a value of `ty`, if it is one. A duration is a duration literal in a
/// string (`"90s"`), with no jitter range; an enum default is its word, a struct's a table of
/// its fields, each left out its own default, and an optional's a value of its type. A time
/// has none.
fn default_value(default: &toml::Value, ty: &ValueType) -> Option<Value> {
    Some(match (ty, default) {
        // TOML has no null, so an optional's default is a value of its type.
        (ValueType::Optional(item, _), default) => default_value(default, item)?,
        (ValueType::Int { .. }, toml::Value::Integer(n)) => Value::Int(*n),
        (ValueType::Float, toml::Value::Float(f)) => Value::Float(Float::new(*f)?),
        (ValueType::Bool, toml::Value::Boolean(b)) => Value::Bool(*b),
        (ValueType::Str(_), toml::Value::String(s)) => Value::Str(s.clone()),
        (ValueType::Duration, toml::Value::String(s)) => Value::Duration(duration_ms(s)?),
        (ValueType::Enum(words), toml::Value::String(s)) if words.contains(s) => {
            Value::Str(s.clone())
        }
        (ValueType::DeclaredEnum(members), toml::Value::String(s)) if members.has(s) => {
            Value::Str(s.clone())
        }
        (ValueType::PluginStruct(of), toml::Value::Table(entries)) => {
            let fields = entries
                .iter()
                .map(|(name, value)| {
                    Some((
                        name.clone(),
                        default_value(value, &of.named_field_type(name)?)?,
                    ))
                })
                .collect::<Option<Entries>>()?;
            of.filled(fields)?
        }
        (ValueType::List(item), toml::Value::Array(items)) => Value::List(
            items
                .iter()
                .map(|v| default_value(v, item))
                .collect::<Option<_>>()?,
        ),
        (ValueType::Map(item, _), toml::Value::Table(entries)) => Value::Map(
            entries
                .iter()
                .map(|(k, v)| Some((k.clone(), default_value(v, item)?)))
                .collect::<Option<_>>()?,
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::read;
    use crate::package::PluginShape;

    /// The refusal `read` gives a provider's manifest holding `tables` under its header.
    fn refused(tables: &str) -> String {
        let text = format!(
            "name = \"@test/tracker\"\nversion = \"0.1.0\"\nproto = 2\nshape = \"provider\"\n\
             exec = \"afkd-test-tracker\"\n\n{tables}"
        );
        read(&text, "@test/tracker", PluginShape::Provider)
            .expect_err("a manifest with a member or word out of Ada_Case is refused")
    }

    #[test]
    fn an_enum_member_in_lower_snake_is_refused() {
        let problem =
            refused("[[enum]]\nname = \"Status\"\nvalues = [\"Backlog\", \"in_review\"]\n");
        assert_eq!(
            problem,
            "declares member `in_review` on enum `Status`, which is not Ada_Case; name it \
             `In_Review`"
        );
    }

    #[test]
    fn a_kind_settings_word_in_lower_snake_is_refused() {
        let problem = refused(
            "[[kind]]\nname = \"deep\"\nrole = \"worker\"\n\n[[kind.setting]]\nname = \"tier\"\n\
             type = \"enum\"\nvalues = [\"Small\", \"large\"]\n",
        );
        assert_eq!(
            problem,
            "declares setting `tier` on kind `deep` with enum word `large`, which is not \
             Ada_Case; name it `Large`"
        );
    }
}
