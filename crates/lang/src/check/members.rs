//! Enum members that carry values (reference §2.4): building one, `Failed("red", 101)` or
//! `Build.Failed(…)`, each value checked against its place's type, and reading the values
//! by position in a match arm's pattern, `Failed(why, _)` (§4.14). The value types live
//! in the declaration alone, read once an enum as struct fields are, so an enum that
//! carries itself needs no cyclic type.

use std::rc::Rc;

use super::shown::ShownName;
use super::{enum_type, no_member_of, Cases, Checker, DeclKey, Scope, Target, Why, VALUE};
use crate::ast::{self, Arg, DeclValue, Expr, ExprKind, Member, PatternKind, PlaceKind};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::parser::{result_member, NAMELESS_VALUES};
use crate::resolve::{flatten, member_key, member_span};
use crate::suggest::snippet;
use crate::types::{with_article as a, EnumType, Type};

/// A member of an enum: its name, and the types of the values it carries, each typed in
/// the declaration's file; none for a member that carries nothing.
pub(super) type MemberOf<'a> = (&'a str, Rc<[Type]>);

/// The callee of a member build.
pub(super) enum Built<'a> {
    /// `Member`, a bare name that is a member of the enum `ty` the context expects.
    Bare { ty: Type, name: &'a str, span: Span },
    /// `Enum.member` or `pkg.Enum.member`, of enum `ty`; `shown` is where `Enum` or
    /// `pkg.Enum` is written, and `written` the declaration written there: the enum, or an
    /// alias of it.
    Full {
        ty: Type,
        member: &'a Member,
        shown: Span,
        written: &'a ast::Decl,
    },
}

impl<'a> Checker<'a> {
    /// The members of enum `e`, in declaration order, with the types of the values each
    /// carries; `None` for afkd's and a plugin's sets of words, whose members carry
    /// nothing. Typed once an enum.
    pub(super) fn enum_members(&self, e: &EnumType) -> Option<Rc<[MemberOf<'a>]>> {
        let (pkg, name) = e.name.as_ref()?;
        let (decl, file) = self.type_decl(pkg, name, e.local)?;
        let key: DeclKey = decl;
        if let Some(members) = self.enum_members.borrow().get(&key) {
            return Some(Rc::clone(members));
        }
        let DeclValue::Enum(decl) = &decl.value else {
            return None;
        };
        let members: Rc<[MemberOf<'a>]> = decl
            .members
            .iter()
            .map(|member| {
                let values = member
                    .values
                    .iter()
                    .map(|value| self.written_type(file, &value.ty))
                    .collect();
                (member.name.name.as_str(), values)
            })
            .collect();
        self.enum_members
            .borrow_mut()
            .insert(key, Rc::clone(&members));
        Some(members)
    }

    /// The types of the values member `member` of enum `e` carries; empty for one that
    /// carries nothing, or that `e` lacks.
    pub(super) fn member_values(&self, e: &EnumType, member: &str) -> Rc<[Type]> {
        self.enum_members(e)
            .and_then(|members| {
                members
                    .iter()
                    .find(|(name, _)| *name == member)
                    .map(|(_, values)| Rc::clone(values))
            })
            .unwrap_or_else(|| Rc::from([]))
    }

    /// Member `member` of enum `e` as a pattern writes it: `Queued`, or `Failed(_, _)` with a
    /// `_` for each value it carries.
    pub(super) fn member_pattern(&self, e: &EnumType, member: &str) -> String {
        let places = self.member_values(e, member).len();
        if places == 0 {
            return member.to_owned();
        }
        format!("{member}({})", vec!["_"; places].join(", "))
    }

    /// What `callee` names when the call it is the callee of builds an enum's member: a bare
    /// `Member` of the enum `expected` is, which is that member before any name of that
    /// spelling (§5.2), or `Enum.Member` or `pkg.Enum.Member` of an enum the file sees. A
    /// bare `Ok(…)` or `Err(…)` builds a result, not a member, where a result is expected.
    pub(super) fn member_callee(
        &self,
        sc: &Scope<'a>,
        callee: &'a Expr,
        expected: Option<&Type>,
    ) -> Option<Built<'a>> {
        if let ExprKind::Name(name) = &callee.kind {
            return match expected.map(Type::non_nil) {
                Some(ty @ Type::Enum(e)) if e.has(name) => Some(Built::Bare {
                    ty: ty.clone(),
                    name,
                    span: callee.span,
                }),
                _ => self.full_member_callee(sc, callee),
            };
        }
        self.full_member_callee(sc, callee)
    }

    /// `Enum.Member` or `pkg.Enum.Member`, `callee`, of an enum the file sees.
    fn full_member_callee(&self, sc: &Scope<'a>, callee: &'a Expr) -> Option<Built<'a>> {
        let (root, members) = flatten(callee);
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        if name == "_" || sc.local(name).is_some() {
            return None;
        }
        // An alias of an enum builds its members as the enum does (§5.12).
        let resolved = self.resolved;
        match (self.lookup(sc.file, name, root.span)?, members.as_slice()) {
            (Target::Decl { pkg, decl: written }, [(member, _)]) => {
                let (pkg, decl) = resolved.enum_of(self.program, sc.file, pkg, written);
                matches!(decl.value, DeclValue::Enum(_)).then(|| Built::Full {
                    ty: enum_type(pkg, decl, self.local_key(sc.file, decl)),
                    member,
                    shown: root.span,
                    written,
                })
            }
            (Target::Package(pkg), [(ty, _), (member, _)]) => {
                let declared = resolved.packages.get(pkg)?.names.get(&member_key(ty))?;
                let (pkg, decl) = resolved.enum_of(self.program, sc.file, pkg, declared.decl);
                matches!(decl.value, DeclValue::Enum(_)).then(|| Built::Full {
                    ty: enum_type(pkg, decl, None),
                    member,
                    shown: Span::new(root.span.start, member_span(ty).end),
                    written: declared.decl,
                })
            }
            _ => None,
        }
    }

    /// `call`, a member build `built(args)` (§5.2): the member's values, one for each place
    /// it carries, in order, each of its place's type. Its enum is the one the context
    /// expects for a bare `Member`, the one written for `Enum.Member`. A build whose enum or
    /// member is not known still types its values, with nothing expected of them.
    pub(super) fn member_build(
        &mut self,
        sc: &mut Scope<'a>,
        call: &'a Expr,
        callee: &'a Expr,
        built: Built<'a>,
        args: &'a [Arg],
    ) -> Type {
        let (ty, name, at, prefix, named) = match built {
            Built::Bare { ty, name, span } => {
                let named = self.shown_name(sc.file, span, None, &ty);
                (ty, name.to_owned(), span, String::new(), named)
            }
            Built::Full {
                ty,
                member,
                shown,
                written,
            } => {
                let prefix = format!("{}.", self.text(sc.file, shown));
                let named = self.shown_name(sc.file, shown, Some(written), &ty);
                (ty, member_key(member), member_span(member), prefix, named)
            }
        };
        let Type::Enum(e) = &ty else {
            unreachable!("an enum's type is an enum");
        };
        if !e.has(&name) {
            let diag = no_member_of(at, &named, e, &name, &prefix);
            self.push(sc.file, named.noted(diag));
            return self.loose_values(sc, args);
        }
        self.member_calls
            .insert((sc.file, callee.span), name.clone());
        let values = self.member_values(e, &name);
        let shown = self.text(sc.file, callee.span);
        if values.is_empty() {
            let diag = Diagnostic::error(call.span, format!("{named}.{name} takes no values"));
            self.push(sc.file, named.noted(diag).hint(format!("write {shown}")));
            self.loose_values(sc, args);
            return ty;
        }
        if let Some(named) = args.iter().find_map(|arg| arg.name.as_ref()) {
            let written: Vec<String> = args
                .iter()
                .map(|arg| snippet(self.text(sc.file, arg.value.span)))
                .collect();
            self.push(
                sc.file,
                Diagnostic::error(named.span, NAMELESS_VALUES)
                    .hint(format!("drop the names: {shown}({})", written.join(", "))),
            );
        }
        if args.len() != values.len() {
            let types = member_types(&name, &values);
            let diag = Diagnostic::error(
                call.span,
                format!(
                    "{named}.{name} takes {}, found {}",
                    count_values(values.len()),
                    args.len()
                ),
            );
            self.push(
                sc.file,
                named
                    .noted(diag)
                    .hint(format!("write a value for each of {types}")),
            );
            self.loose_values(sc, args);
            return ty;
        }
        for (arg, place) in args.iter().zip(values.iter()) {
            self.expect(sc, &arg.value, place, VALUE, Why::Plain);
        }
        ty
    }

    /// Reports member `member` of enum `e`, named `ty`, which carries values, written at
    /// `span` without them, as `shown`: `Failed` or `Build.Failed`.
    pub(super) fn member_alone(
        &mut self,
        sc: &Scope<'a>,
        span: Span,
        ty: &ShownName,
        e: &EnumType,
        member: &str,
        shown: &str,
    ) {
        let values = self.member_values(e, member);
        if values.is_empty() {
            return;
        }
        let places = vec!["…"; values.len()].join(", ");
        let types = member_types(member, &values);
        let diag = Diagnostic::error(
            span,
            format!("{ty}.{member} takes {}", count_values(values.len())),
        );
        self.push(
            sc.file,
            ty.noted(diag).hint(format!(
                "write {shown}({places}) with a value for each of {types}"
            )),
        );
    }

    /// Reports `Ok` or `Err`, `member`, written at `span` without the value it carries,
    /// where result type `ty` is expected, whose `member` carries a `carried`.
    pub(super) fn result_member_alone(
        &mut self,
        sc: &Scope<'a>,
        span: Span,
        ty: &Type,
        member: &str,
        carried: &Type,
    ) {
        // A result that gives nothing is written `Ok()`: it has no value to leave out.
        let (message, hint) = if *carried == Type::Nil {
            (
                format!("{ty}.{member} is written {member}()"),
                format!("a result that gives nothing carries no value: write {member}()"),
            )
        } else {
            let types = member_types(member, std::slice::from_ref(carried));
            (
                format!("{ty}.{member} takes {}", count_values(1)),
                format!("write {member}(…) with a value for each of {types}"),
            )
        };
        self.push(sc.file, Diagnostic::error(span, message).hint(hint));
    }

    /// Reports at `span`, in `file`, that the value of the result `shown`, a `result[_, E]`
    /// a parameter takes whatever its value, is read, with `hint` for what to write.
    pub(super) fn never_read(&mut self, file: FileId, span: Span, shown: &Type, hint: String) {
        self.push(
            file,
            Diagnostic::error(span, format!("the value of {shown} is never read")).hint(hint),
        );
    }

    /// The types the places of `pattern`, an arm of a match whose cases are `cases`, bind,
    /// one for each place written; `Unknown` where the member or its types are not known.
    /// A result's `Ok` and `Err` each carry one value, its `T` or its `E`, except the `Ok` of
    /// a `result[nil, E]`, which carries none and is written `Ok()`. A member pattern whose
    /// places are not one for each value the member carries is reported, which the second
    /// of the pair says: that arm still takes its case, as the one mistake is the one error.
    pub(super) fn place_types(
        &mut self,
        sc: &Scope<'a>,
        cases: &Cases,
        pattern: &ast::Pattern,
    ) -> (Vec<Type>, bool) {
        let PatternKind::Member { name, places } = &pattern.kind else {
            return (Vec::new(), false);
        };
        let written = places.as_ref().map_or(0, Vec::len);
        let unknown = || vec![Type::Unknown; written];
        let member = &name.name;
        // A result that gives nothing is matched `Ok()`: no place, so nothing it binds.
        let mut gives_nothing = false;
        let (values, pattern_shown) = match cases {
            Cases::Result(value, error) => match result_member(member) {
                // A result's value type `_` is never read: `Ok(_)` alone matches it.
                Some(true) if **value == Type::Discard => {
                    let names_it = matches!(
                        places.as_deref(),
                        Some([place]) if matches!(place.kind, PlaceKind::Bind(_) | PlaceKind::Literal(_))
                    );
                    if names_it {
                        let shown = Type::Result(value.clone(), error.clone());
                        self.never_read(sc.file, pattern.span, &shown, "write Ok(_)".to_owned());
                        return (unknown(), true);
                    }
                    (Rc::from([Type::Discard]), format!("{member}(_)"))
                }
                Some(true) if **value == Type::Nil => {
                    gives_nothing = true;
                    (Rc::from([]), format!("{member}()"))
                }
                Some(ok) => {
                    let carried = if ok { value } else { error };
                    (Rc::from([(**carried).clone()]), format!("{member}(_)"))
                }
                None => return (unknown(), false),
            },
            Cases::Enum(e) if e.has(member) => (
                self.member_values(e, member),
                self.member_pattern(e, member),
            ),
            _ => return (unknown(), false),
        };
        let carried = values.len();
        let message = match places {
            // `Ok()` is the whole pattern of a result that gives nothing.
            Some(places) if gives_nothing && places.is_empty() => return (Vec::new(), false),
            None if gives_nothing => {
                format!("{member} is written {member}() on a result that gives nothing")
            }
            None if carried > 0 => format!("{member} carries {}", count_values(carried)),
            Some(_) if carried == 0 => format!("{member} carries no values"),
            Some(places) if places.len() != carried => format!(
                "{member} carries {}, found {}",
                count_values(carried),
                places.len()
            ),
            _ => return (values.to_vec(), false),
        };
        let hint = format!("write {pattern_shown}");
        self.push(sc.file, Diagnostic::error(pattern.span, message).hint(hint));
        (unknown(), true)
    }

    /// Judges the literal places of `pattern`, an arm of a match whose places have the
    /// types `places`, one each, as a comparison of the place with the literal is judged
    /// (§6.3): the types must join, the joined type compare, and `nil` meet a `T?`. Whether
    /// the arm has any literal place, which is the arm's whole difference to coverage.
    pub(super) fn literal_places(
        &mut self,
        sc: &mut Scope<'a>,
        pattern: &'a ast::Pattern,
        places: &[Type],
    ) -> bool {
        let PatternKind::Member {
            name,
            places: Some(written),
        } = &pattern.kind
        else {
            return false;
        };
        let mut any = false;
        for (i, place) in written.iter().enumerate() {
            let PlaceKind::Literal(literal) = &place.kind else {
                continue;
            };
            any = true;
            let held = places.get(i).cloned().unwrap_or(Type::Unknown);
            let shown = if written.len() == 1 {
                format!("{}'s value", name.name)
            } else {
                format!("{}'s value {}", name.name, i + 1)
            };
            self.literal_place(sc, literal, &held, &shown, place.span);
        }
        any
    }

    /// Judges the one `literal` against the place of type `held`, written `shown` in a
    /// message.
    fn literal_place(
        &mut self,
        sc: &mut Scope<'a>,
        literal: &'a Expr,
        held: &Type,
        shown: &str,
        span: Span,
    ) {
        if matches!(literal.kind, ExprKind::Nil) {
            match held {
                // No place of a result that gives nothing reaches here: `Ok()` has none.
                Type::Optional(_) | Type::Never | Type::Unknown | Type::Nil => {}
                Type::Result(..) => self.not_comparable_as(sc, span, shown, held),
                _ => self.push(
                    sc.file,
                    Diagnostic::error(span, format!("{shown} is {}, which is never nil", a(held)))
                        .hint(format!(
                            "only a T? may be nil, and {} always holds a value: drop the literal",
                            a(held)
                        )),
                ),
            }
            return;
        }
        let ty = self.expr(
            sc,
            literal,
            self.contextual(sc, literal).then_some(held),
            VALUE,
        );
        match held.join(&ty) {
            None => self.push(
                sc.file,
                Diagnostic::error(span, format!("cannot compare {held} with {ty}"))
                    .hint("compare values of one type"),
            ),
            Some(joined) if !self.comparable(&joined) => {
                self.not_comparable_as(sc, span, shown, &joined);
            }
            Some(_) => {}
        }
    }

    /// Types `args`, a build's values no place takes, with nothing expected of them:
    /// `Unknown`, so the build, already reported, adds no second error.
    fn loose_values(&mut self, sc: &mut Scope<'a>, args: &'a [Arg]) -> Type {
        for arg in args {
            self.expr(sc, &arg.value, None, VALUE);
        }
        Type::Unknown
    }
}

/// Member `member` with the types of its values, `failed(str, int)`, as a hint writes
/// it.
fn member_types(member: &str, values: &[Type]) -> String {
    let types: Vec<String> = values.iter().map(ToString::to_string).collect();
    format!("{member}({})", types.join(", "))
}

/// `1 value`, `2 values`.
fn count_values(n: usize) -> String {
    if n == 1 {
        "1 value".to_owned()
    } else {
        format!("{n} values")
    }
}
