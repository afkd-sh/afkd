//! `json.decode[T](text)` at load (reference §14.10): the shape of `T` the decoder reads the
//! text as, built from the written type before the checker runs. The checker builds the same
//! shape, `Checked::decode_shapes`, from the types it works out after the constants are
//! evaluated, so [`Resolver::decode_shape`] follows `shape_of`, `shape_written`, `key_shape`
//! and `tagged` of `check/reply.rs` over the written type, an alias read through
//! [`Resolver::unalias`] and what a generic alias or struct is given through [`Given`]; a test
//! holds the two equal.

use std::rc::Rc;
use std::sync::Arc;

use crate::ast::{self, DeclValue, EnumDecl, QName, TypeKind};
use crate::collection;
use crate::diag::Span;
use crate::package::FileId;
use crate::parser::MAX_DEPTH;
use crate::reply::{
    def_word, free_def, member_lines, ReplyEnum, ReplyShape, ReplyStruct, Shape, ShapeField,
    ShapeMember,
};
use crate::resolve::{identity, Resolver, Target};
use crate::types::{EnumType, Type as Checked};

use super::{json_decode_at_load, Given, Value};

/// What a decode at load reads its text as: the shape of its type, and the qualified identity
/// (§3.6) of each of the shape's structs, by index, which names the struct values it builds.
pub(super) struct Decoding {
    pub(super) shape: ReplyShape,
    pub(super) identities: Vec<String>,
}

/// An alias a type is written as, one step.
struct WrittenAlias<'p, 't> {
    /// The file it is declared in.
    file: FileId,
    alias: &'p ast::AliasDecl,
    /// The types it is written with.
    args: &'t [ast::Type],
    /// Its description, from the `///` lines above its declaration.
    description: Option<&'p str>,
}

/// A struct or an enum a shape names: its declaration and the name its type is shown as, so
/// `Box[int]` and `Box[str]` are two.
type Key = (*const ast::Decl, String);

/// The structs and enums with a member that carries values a shape names, each once, as the
/// checker's `Defs` finds them.
#[derive(Default)]
struct Defs {
    structs: Vec<(Key, ReplyStruct)>,
    enums: Vec<(Key, ReplyEnum)>,
    identities: Vec<String>,
}

impl Defs {
    /// The `$defs` key of the next type whose word is `word`.
    fn free(&self, word: &str) -> String {
        free_def(word, |key| {
            self.structs.iter().any(|(_, s)| s.def == key)
                || self.enums.iter().any(|(_, e)| e.def == key)
        })
    }
}

/// `T?` of the shape of a `T`: an optional `T` is that `T`, a description its alias gives
/// kept on the type inside.
fn optional(inner: Shape) -> Shape {
    match inner {
        Shape::Optional(inner) => Shape::Optional(inner),
        Shape::Described { shape, description } => match optional(*shape) {
            Shape::Optional(inner) => Shape::Optional(Box::new(Shape::Described {
                shape: inner,
                description,
            })),
            other => other,
        },
        other => Shape::Optional(Box::new(other)),
    }
}

impl<'p> Resolver<'p, '_> {
    /// The shape `json.decode` reads its text as for type `ty`, written in `file`, with each
    /// struct's identity; `None` where the checker has none, for it reports the type: a name
    /// that names nothing, a duration, a schema, a plugin's struct, a `result`, or a map key
    /// that is neither `str` nor an enum, and for a type nested past [`MAX_DEPTH`].
    pub(super) fn decode_shape<'t>(&self, file: FileId, ty: &'t ast::Type) -> Option<Decoding>
    where
        'p: 't,
    {
        let given = Given::default();
        let shown = self.shown(file, ty, &given, 0)?;
        let mut defs = Defs::default();
        let root = self.part(file, ty, &given, false, &mut defs, 0)?;
        Some(Decoding {
            shape: ReplyShape {
                shown,
                root,
                structs: defs.structs.into_iter().map(|(_, s)| s).collect(),
                enums: defs.enums.into_iter().map(|(_, e)| e).collect(),
            },
            identities: defs.identities,
        })
    }

    /// What the decode `whole`, a call written in `file` whose callee spans `whole`, gives for
    /// `passed` when it reads its text as type `ty`: the twin's answer. The shape is built
    /// once for each call written, so a decode run in a loop does not build it again. `None`
    /// where the type has no shape.
    pub(super) fn decode_at_load<'t>(
        &mut self,
        file: FileId,
        whole: Span,
        ty: &'t ast::Type,
        passed: Vec<(Option<&str>, Value)>,
    ) -> Option<Result<Value, String>>
    where
        'p: 't,
    {
        if !self.memo.decodes.contains_key(&(file, whole)) {
            let built = self.decode_shape(file, ty).map(Rc::new);
            self.memo.decodes.insert((file, whole), built);
        }
        let decoding = self.memo.decodes[&(file, whole)].clone()?;
        json_decode_at_load(passed, &decoding.shape, &decoding.identities)
    }

    /// The shape of the type `ty`, written in `file` where `given` holds the types written for
    /// the type parameters it may name, added to `defs`. `written` is whether the place writes
    /// the type, as a struct's field does: a position written as a described alias carries the
    /// alias's description, and a type parameter's type is shaped as no place writes it.
    fn part<'t>(
        &self,
        file: FileId,
        ty: &'t ast::Type,
        given: &Given<'t>,
        written: bool,
        defs: &mut Defs,
        depth: usize,
    ) -> Option<Shape>
    where
        'p: 't,
    {
        if depth > MAX_DEPTH {
            return None;
        }
        let depth = depth + 1;
        if let Some((at, arg, outer)) = given.get(ty) {
            return self.part(at, arg, &outer, false, defs, depth);
        }
        let (file, ty, given) = if written {
            if let Some(aliased) = self.written_alias(file, ty) {
                let WrittenAlias {
                    file: alias_file,
                    alias,
                    args,
                    description,
                } = aliased;
                let inner = given.taken(&alias.type_params, args, file);
                let shape = self.part(alias_file, &alias.ty, &inner, true, defs, depth)?;
                return Some(match description {
                    Some(text) => Shape::Described {
                        shape: Box::new(shape),
                        description: text.to_owned(),
                    },
                    None => shape,
                });
            }
            (file, ty, given.clone())
        } else {
            self.unalias(file, ty, given.clone())
        };
        Some(match &ty.kind {
            TypeKind::String => Shape::String,
            TypeKind::Int => Shape::Int,
            TypeKind::Float => Shape::Float,
            TypeKind::Bool => Shape::Bool,
            TypeKind::List(item) => Shape::List(Box::new(
                self.part(file, item, &given, written, defs, depth)?,
            )),
            TypeKind::Map(key, value) => {
                let key = self.key_shape(file, key, &given, depth)?;
                let value = self.part(file, value, &given, written, defs, depth)?;
                Shape::Map(Box::new(key), Box::new(value))
            }
            TypeKind::Optional(inner) => {
                optional(self.part(file, inner, &given, written, defs, depth)?)
            }
            TypeKind::Named(name) => self.named(file, name, &[], &given, defs, depth)?,
            TypeKind::Applied { name, args } => {
                self.named(file, name, args, &given, defs, depth)?
            }
            _ => return None,
        })
    }

    /// The alias type `ty`, written in `file`, names as written, one step; `None` when it names
    /// none, or one with the wrong number of types, which the checker reports. One that takes
    /// type parameters is written with its types, `Slot[int]` (§5.12).
    fn written_alias<'t>(&self, file: FileId, ty: &'t ast::Type) -> Option<WrittenAlias<'p, 't>>
    where
        'p: 't,
    {
        let (name, args) = match &ty.kind {
            TypeKind::Named(name) => (name, &[][..]),
            TypeKind::Applied { name, args } => (&**name, args.as_slice()),
            _ => return None,
        };
        let (pkg, decl) = self.decl_written(file, name)?;
        let DeclValue::Alias(alias) = &decl.value else {
            return None;
        };
        if alias.type_params.len() != args.len() {
            return None;
        }
        // A local alias is declared in the file that names it.
        let file = self.top_file(pkg, decl).unwrap_or(file);
        Some(WrittenAlias {
            file,
            alias,
            args,
            description: decl.description.as_deref(),
        })
    }

    /// The shape of a map's key of type `key`: its members for an enum whose members carry
    /// none, so a reply's key is one of them, and a string for `str`; `None` for any other.
    fn key_shape<'t>(
        &self,
        file: FileId,
        key: &'t ast::Type,
        given: &Given<'t>,
        depth: usize,
    ) -> Option<Shape>
    where
        'p: 't,
    {
        match self.part(file, key, given, false, &mut Defs::default(), depth)? {
            shape @ (Shape::String | Shape::Enum { .. }) => Some(shape),
            _ => None,
        }
    }

    /// The shape of the type `name`, written in `file` with the types `args` in brackets after
    /// it: a struct, an enum, or a std package's or a plugin's enum.
    fn named<'t>(
        &self,
        file: FileId,
        name: &'t QName,
        args: &'t [ast::Type],
        given: &Given<'t>,
        defs: &mut Defs,
        depth: usize,
    ) -> Option<Shape>
    where
        'p: 't,
    {
        let Some((pkg, decl)) = self.decl_named(file, name) else {
            let foreign = self.foreign_enum(file, name).filter(|_| args.is_empty())?;
            return Some(Shape::Enum {
                members: foreign.members.clone(),
                description: collection::std_enum_description(&foreign, self.program.agents),
            });
        };
        match &decl.value {
            DeclValue::Struct(st) => {
                if st.type_params.len() != args.len() {
                    return None;
                }
                let label = self.label(file, decl, args, given, depth)?;
                let key = (std::ptr::from_ref(decl), label.clone());
                if let Some(i) = defs.structs.iter().position(|(seen, _)| *seen == key) {
                    return Some(Shape::Struct(i));
                }
                let def = defs.free(&def_word(&label));
                let i = defs.structs.len();
                // Placed before its fields, so a field of its own type finds it.
                let placed = ReplyStruct {
                    name: label,
                    def,
                    fields: Vec::new(),
                    description: decl.description.clone(),
                };
                defs.structs.push((key, placed));
                defs.identities.push(identity(pkg, &decl.name.name));
                // A struct's fields are read in its own file, a local one's where it is named.
                let at = self.top_file(pkg, decl).unwrap_or(file);
                let inner = given.taken(&st.type_params, args, file);
                let mut fields = Vec::with_capacity(st.fields.len());
                for field in &st.fields {
                    let ty = field.ty.as_ref()?;
                    fields.push(ShapeField {
                        name: field.name.name.clone(),
                        shape: self.part(at, ty, &inner, true, defs, depth)?,
                        description: field.description.clone(),
                    });
                }
                defs.structs[i].1.fields = fields;
                Some(Shape::Struct(i))
            }
            DeclValue::Enum(en) if args.is_empty() => {
                if en.members.iter().any(|member| !member.values.is_empty()) {
                    let at = self.top_file(pkg, decl).unwrap_or(file);
                    return self.tagged(at, decl, en, defs, depth);
                }
                Some(Shape::Enum {
                    members: en.members.iter().map(|m| m.name.name.clone()).collect(),
                    description: plain_description(decl, en),
                })
            }
            _ => None,
        }
    }

    /// The shape of enum `decl`, declared in `file`, a member of which carries values, added to
    /// `defs` once.
    fn tagged(
        &self,
        file: FileId,
        decl: &'p ast::Decl,
        en: &'p EnumDecl,
        defs: &mut Defs,
        depth: usize,
    ) -> Option<Shape> {
        let name = decl.name.name.clone();
        let key = (std::ptr::from_ref(decl), name.clone());
        if let Some(i) = defs.enums.iter().position(|(seen, _)| *seen == key) {
            return Some(Shape::Tagged(i));
        }
        let def = defs.free(&name);
        let i = defs.enums.len();
        // Placed before its members, so a value of its own type finds it.
        let placed = ReplyEnum {
            name,
            def,
            members: Vec::new(),
            description: decl.description.clone(),
        };
        defs.enums.push((key, placed));
        let given = Given::default();
        let mut members = Vec::with_capacity(en.members.len());
        for member in &en.members {
            let mut values = Vec::with_capacity(member.values.len());
            for value in &member.values {
                values.push(self.part(file, &value.ty, &given, false, defs, depth)?);
            }
            members.push(ShapeMember {
                name: member.name.name.clone(),
                values,
                description: member.description.clone(),
            });
        }
        defs.enums[i].1.members = members;
        Some(Shape::Tagged(i))
    }

    /// The enum of a std package or a provider plugin that `name`, written in `file`, names:
    /// `time.Weekday`, an agent package's `Effort`, `kanban.Prio`.
    fn foreign_enum(&self, file: FileId, name: &QName) -> Option<Arc<EnumType>> {
        let [first, second] = name.segments.as_slice() else {
            return None;
        };
        match self.lookup_root(file, &first.name)? {
            Target::Std(ns) => match collection::std_enum(ns, &second.name, self.program.agents)? {
                Checked::Enum(e) => Some(e),
                _ => None,
            },
            Target::Plugin => self
                .plugin_schema(file, &first.name)?
                .enums
                .get(&second.name)
                .cloned(),
            _ => None,
        }
    }

    /// The name struct `decl`, written in `file` with the types `args`, is shown as: `Box` or
    /// `Box[list[str]]`.
    fn label<'t>(
        &self,
        file: FileId,
        decl: &ast::Decl,
        args: &'t [ast::Type],
        given: &Given<'t>,
        depth: usize,
    ) -> Option<String>
    where
        'p: 't,
    {
        let mut label = decl.name.name.clone();
        if !args.is_empty() {
            let mut shown = Vec::with_capacity(args.len());
            for arg in args {
                shown.push(self.shown(file, arg, given, depth)?);
            }
            label = format!("{label}[{}]", shown.join(", "));
        }
        Some(label)
    }

    /// The type `ty`, written in `file`, as the checker's type of it is shown (§5.1):
    /// `list[Row]`, `Row?`, `map[Level, int]`, `Box[list[str]]`, `time.Weekday`.
    fn shown<'t>(
        &self,
        file: FileId,
        ty: &'t ast::Type,
        given: &Given<'t>,
        depth: usize,
    ) -> Option<String>
    where
        'p: 't,
    {
        if depth > MAX_DEPTH {
            return None;
        }
        let depth = depth + 1;
        let (file, ty, given) = self.unalias(file, ty, given.clone());
        Some(match &ty.kind {
            TypeKind::String => "str".to_owned(),
            TypeKind::Int => "int".to_owned(),
            TypeKind::Float => "float".to_owned(),
            TypeKind::Bool => "bool".to_owned(),
            TypeKind::List(item) => format!("list[{}]", self.shown(file, item, &given, depth)?),
            TypeKind::Map(key, value) => format!(
                "map[{}, {}]",
                self.shown(file, key, &given, depth)?,
                self.shown(file, value, &given, depth)?
            ),
            TypeKind::Optional(inner) => {
                let inner = self.shown(file, inner, &given, depth)?;
                if inner.ends_with('?') {
                    inner
                } else {
                    format!("{inner}?")
                }
            }
            TypeKind::Named(name) => self.named_shown(file, name, &[], &given, depth)?,
            TypeKind::Applied { name, args } => {
                self.named_shown(file, name, args, &given, depth)?
            }
            _ => return None,
        })
    }

    /// [`shown`](Self::shown) of the struct or enum `name`, written in `file` with the types
    /// `args`.
    fn named_shown<'t>(
        &self,
        file: FileId,
        name: &'t QName,
        args: &'t [ast::Type],
        given: &Given<'t>,
        depth: usize,
    ) -> Option<String>
    where
        'p: 't,
    {
        let Some((_, decl)) = self.decl_named(file, name) else {
            let foreign = self.foreign_enum(file, name).filter(|_| args.is_empty())?;
            return foreign.name.as_ref().map(|(_, name)| name.clone());
        };
        match &decl.value {
            DeclValue::Struct(st) if st.type_params.len() == args.len() => {
                self.label(file, decl, args, given, depth)
            }
            DeclValue::Enum(_) if args.is_empty() => Some(decl.name.name.clone()),
            _ => None,
        }
    }
}

/// The description of enum `decl`, whose members carry nothing (reference §1.2): its own text,
/// then a blank line and a `name: text` line for each described member, or either alone.
fn plain_description(decl: &ast::Decl, en: &EnumDecl) -> Option<String> {
    let lines = member_lines(
        en.members
            .iter()
            .map(|member| (member.name.name.as_str(), member.description.as_deref())),
    );
    match (&decl.description, lines) {
        (Some(own), Some(lines)) => Some(format!("{own}\n\n{lines}")),
        (own, lines) => own.clone().or(lines),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::path::Path;

    use crate::check::{check, CheckOptions};
    use crate::package::{load_from, LoadOptions, Tests, Tree};
    use crate::resolve::{
        decode_identities_at_load, decode_shapes_at_load, resolve, ResolveOptions,
    };
    use crate::schema::{PluginSchema, Schemas};

    struct NoPlugins;

    impl Schemas for NoPlugins {
        fn plugin(&self, _: &str) -> Option<&PluginSchema> {
            None
        }

        fn has_skill(&self, _: &str) -> bool {
            true
        }

        fn agents(&self) -> &'static [crate::agent::AgentDecl] {
            crate::agent::fixture()
        }
    }

    const DAEMON: &str = r#"import "ai:claude"; import "shared"; import "std:json"; import "std:time"

/// How bad a row is.
Level :: enum {
  /// Worth a look.
  Low,
  High,
}
Build :: enum { Queued, Running(Row), Failed(str, int) }
/// One row — 日本 ✓.
Row :: struct {
  /// Who it is.
  name: str,
  level: Level,
  seats: int?,
}
Tree :: struct { label: str, kids: list[Tree] }
Box[T] :: struct { item: T }
Names :: list[str]
Labels[T] :: map[str, T]
/// The people on a row.
People :: list[Row]
Maybe :: Row?
Slot :: struct {
  day: time.Weekday,
  by_day: map[time.Weekday, int],
  effort: claude.Effort,
  build: Build,
  people: People,
  who: Maybe?,
  boxed: Box[Labels[int]],
}

TEXT :: "null"

LIST    :: json.decode[list[Row]](TEXT)
ONE     :: json.decode[Row?](TEXT)
LEVELS  :: json.decode[map[Level, int]](TEXT)
DAY     :: json.decode[time.Weekday](TEXT)
SLOTTED :: json.decode[Slot](TEXT)
BUILT   :: json.decode[Build](TEXT)
TREED   :: json.decode[Tree](TEXT)
BOXED   :: json.decode[Box[Names]](TEXT)
LABELED :: json.decode[Labels[Row]](TEXT)
REPO    :: json.decode[shared.Repo](TEXT)

rows_of :: proc(text: str) -> list[Row] {
  rows: list[Row] = ok(json.decode(text)) ?? [ ]
  rows
}

ROWS :: rows_of(TEXT)
"#;

    const SHARED: &str = "/// A repo.\nRepo :: struct { path: str, branch: str? }\n";

    #[test]
    fn the_shapes_built_at_load_are_the_shapes_the_checker_builds() {
        let files: BTreeMap<String, String> =
            [("daemon.afk", DAEMON), ("shared/shared.afk", SHARED)]
                .into_iter()
                .map(|(path, text)| (path.to_owned(), text.to_owned()))
                .collect();
        let program = load_from(
            Tree::Memory(&files),
            Path::new("daemon.afk"),
            &LoadOptions {
                installed: &[],
                by_hand: false,
                agents: crate::agent::fixture(),
                tests: Tests::Check,
            },
        );
        let hostname = || "build-01".to_owned();
        let opts = ResolveOptions::new(&[], &NoPlugins, &hostname);
        let at_load = decode_shapes_at_load(&program, &opts);
        let identities = decode_identities_at_load(&program, &opts);
        let resolved = resolve(&program, &opts);
        let checked = check(&program, &resolved, &CheckOptions::new(&[], &NoPlugins));
        let faults: Vec<_> = resolved
            .diagnostics
            .iter()
            .chain(&checked.diagnostics)
            .collect();
        assert!(faults.is_empty(), "{faults:?}");

        let keys: HashSet<_> = at_load.keys().collect();
        let checked_keys: HashSet<_> = checked.decode_shapes.keys().collect();
        assert_eq!(keys, checked_keys);
        assert_eq!(keys.len(), 11, "ten constants and a typed local");
        for (key, shape) in &checked.decode_shapes {
            assert_eq!(at_load.get(key), Some(shape), "{}", shape.shown);
        }

        let mut shown: Vec<&str> = at_load.values().map(|s| s.shown.as_str()).collect();
        shown.sort_unstable();
        assert_eq!(
            shown,
            [
                "Box[list[str]]",
                "Build",
                "Repo",
                "Row?",
                "Slot",
                "Tree",
                "list[Row]",
                "list[Row]",
                "map[Level, int]",
                "map[str, Row]",
                "time.Weekday",
            ]
        );

        let names_of = |shown: &str| -> Vec<String> {
            let (key, _) = at_load.iter().find(|(_, s)| s.shown == shown).unwrap();
            identities[key].clone()
        };
        // `DAY`'s shape is `time.Weekday`'s, with the std description the checker gives.
        let (_, day) = at_load
            .iter()
            .find(|(_, s)| s.shown == "time.Weekday")
            .unwrap();
        let crate::reply::Shape::Enum {
            members,
            description,
        } = &day.root
        else {
            panic!("DAY is an enum: {:?}", day.root);
        };
        assert_eq!(members.len(), 7);
        let description = description.as_deref().expect("time.Weekday is described");
        assert!(
            description.starts_with("A day of the week") && description.ends_with("\nSun: Sunday."),
            "{description}"
        );

        assert_eq!(names_of("list[Row]"), ["Row"]);
        assert_eq!(names_of("Repo"), ["shared.Repo"]);
        assert_eq!(names_of("Tree"), ["Tree"]);
        assert_eq!(names_of("Box[list[str]]"), ["Box"]);
    }
}
