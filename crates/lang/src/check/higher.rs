//! The calls of the `list` functions that take a proc (reference §14.24) and of `fn.compose`
//! (§14.21). Each proc such a function is passed fits the shape its parameter writes as §2.7
//! fits a proc to a proc type: `T` is the item type of the call's list, and `U`, `K`, `B`
//! and `C` are the type of the one value the proc passed returns. The six `list` functions
//! call their proc as a call through a value does (§6.4), and a call through `compose`'s
//! value reaches what a call through each of its procs reaches.

use std::sync::Arc;

use super::{Bound, Checker, Scope, To, Why, VALUE};
use crate::ast::Arg;
use crate::diag::Diagnostic;
use crate::stdlib::{Shape, StdFn};
use crate::types::{article, ProcParam, ProcSig, SigParam, Signature, Type};

/// A proc argument of a `list` or `fn` call: the argument, the parameter it is passed for and
/// the call as written, `list.map`.
struct Passed<'p, 'a> {
    arg: &'a Arg,
    param: &'p SigParam,
    shown: &'p str,
}

/// What a proc a `list` or `fn` call was passed gives the call, once it fits: its type, and the one
/// value it returns, which is `U`, `K`, `B` or `C`.
struct Fitted {
    sig: Arc<ProcSig>,
    ret: Type,
}

impl<'a> Checker<'a> {
    /// The type of `f(…)`, a `list` or `fn` call written `shown`, bound against `sig` as
    /// `bound` (§14.24, §14.21): each proc it was passed checked against its shape and, for the six
    /// that call it, called through as a value; `list[U]`, `list[T]`, `bool`, `T?` or
    /// `proc(x: A) -> C` by the function, `Unknown` where a part is not known.
    pub(super) fn higher_call(
        &mut self,
        sc: &mut Scope<'a>,
        f: &StdFn,
        sig: &Signature,
        bound: &Bound<'a>,
        shown: &str,
    ) -> Type {
        // The list's item type, `T`; an unknown or empty one was reported.
        let item = match &bound.collection {
            Some(Type::List(item)) if !matches!(**item, Type::Unknown | Type::Never) => {
                Some((**item).clone())
            }
            _ => None,
        };
        let mut fitted: Vec<Option<Fitted>> = Vec::new();
        for (index, shape) in f.takes() {
            let Some(arg) = bound.args[index] else {
                fitted.push(None);
                continue;
            };
            // `g` takes what `f` returns.
            let input = match shape {
                Shape::Then => fitted
                    .first()
                    .and_then(Option::as_ref)
                    .map(|f| f.ret.clone()),
                Shape::First => None,
                Shape::Each | Shape::Test | Shape::Key => item.clone(),
            };
            // A proc written inline that leaves a type out is typed against the shape it
            // fits, which gives it the types (§6.4).
            let inline = bound.inline.iter().find(|(i, _)| *i == index);
            // A proc that takes type parameters reads them off what it is passed (§8.7).
            let generic = bound.generic.iter().find(|(i, _)| *i == index);
            let given = if let Some(&(_, value)) = inline {
                let want = open_shape_type(shape, input.as_ref());
                self.expr(sc, value, want.as_ref(), VALUE)
            } else if let Some((_, given)) = bound.procs.iter().find(|(i, _)| *i == index) {
                if let Some(&(_, decl)) = generic {
                    let Some(instance) = self.generic_fit(sc, decl, &arg.value, input.as_ref())
                    else {
                        fitted.push(None);
                        continue;
                    };
                    instance
                } else {
                    given.clone()
                }
            } else {
                fitted.push(None);
                continue;
            };
            if let (true, Type::Proc(called)) = (f.calls_its_proc(), &given) {
                self.called(sc, To::AnyProc(Arc::clone(called)));
            }
            let passed = Passed {
                arg,
                param: &sig.params[index],
                shown,
            };
            fitted.push(self.fit(sc, &passed, shape, input.as_ref(), &given));
        }
        let ret = |at: usize| {
            fitted
                .get(at)
                .and_then(Option::as_ref)
                .map(|f| f.ret.clone())
        };
        match f.name {
            "map" => Type::List(Box::new(ret(0).unwrap_or(Type::Unknown))),
            "filter" | "sort_by" => match (&bound.collection, &item) {
                (Some(list), Some(_)) => list.clone(),
                _ => Type::Unknown,
            },
            "any" | "all" => Type::Bool,
            "find" => item.map_or(Type::Unknown, Type::optional),
            _ => self.composed(&fitted),
        }
    }

    /// `proc(x: A) -> C`, what `fn.compose` gives of `fitted`, its `f` and `g`, recorded so a
    /// call through a value of its type reaches what a call through either reaches;
    /// `Unknown` when either is not known.
    fn composed(&mut self, fitted: &[Option<Fitted>]) -> Type {
        let [Some(first), Some(then)] = fitted else {
            return Type::Unknown;
        };
        let Some(input) = first.sig.params.first() else {
            return Type::Unknown;
        };
        let made = Arc::new(ProcSig {
            params: vec![ProcParam {
                name: "x".to_owned(),
                ty: input.ty.clone(),
                mutable: false,
                named_only: false,
                optional: false,
            }],
            rets: vec![then.ret.clone()],
        });
        self.composed.push((
            Arc::clone(&made),
            [Arc::clone(&first.sig), Arc::clone(&then.sig)],
        ));
        Type::Proc(made)
    }

    /// Checks `given`, the type of the proc `passed`, against `shape`, its letter before the
    /// arrow being `input` (`T`, or for `g` the `B` `f` returns; `A` is the proc's own): it,
    /// with the one value it returns, when it fits. A misfit is reported, and an `input` not
    /// known, or a `given` already reported, checks nothing.
    fn fit(
        &mut self,
        sc: &Scope<'a>,
        passed: &Passed<'_, 'a>,
        shape: Shape,
        input: Option<&Type>,
        given: &Type,
    ) -> Option<Fitted> {
        if matches!(given, Type::Unknown | Type::Never) {
            return None;
        }
        let proc = match given {
            Type::Proc(sig) => Some(sig),
            _ => None,
        };
        // The one value the proc returns, which a letter after the arrow stands for.
        let one = proc.and_then(|sig| match sig.rets.as_slice() {
            [Type::Never] => None,
            [ret] => Some(ret.clone()),
            _ => None,
        });
        let input = match (shape, input) {
            (Shape::First, _) => match proc.map(|sig| sig.params.as_slice()) {
                Some([only]) if !only.named_only => Some(only.ty.clone()),
                _ => None,
            },
            (_, Some(input)) => Some(input.clone()),
            (_, None) => return None,
        };
        let ret = match shape {
            Shape::Test => Some(Type::Bool),
            // An `Unknown` return was reported where it was left open, and fits.
            Shape::Key => one.filter(|ret| {
                matches!(ret, Type::String | Type::Int | Type::Float | Type::Unknown)
            }),
            Shape::Each | Shape::First | Shape::Then => one,
        };
        let (Some(input), Some(ret)) = (input.clone(), ret) else {
            self.shape_mismatch(sc, passed, shape, given, input.as_ref());
            return None;
        };
        let wanted = Arc::new(ProcSig {
            params: vec![ProcParam {
                name: if shape == Shape::Then { "y" } else { "x" }.to_owned(),
                ty: input,
                mutable: false,
                named_only: false,
                optional: false,
            }],
            rets: vec![ret.clone()],
        });
        match proc {
            Some(sig) if sig.fits(&wanted) => Some(Fitted {
                sig: Arc::clone(sig),
                ret,
            }),
            _ => {
                let why = Why::Param {
                    param: passed.param,
                    callee: passed.shown,
                };
                self.mismatch(sc, &passed.arg.value, &Type::Proc(wanted), given, &why);
                None
            }
        }
    }

    /// `expected <shape>, found <given>` at the proc `passed`, whose type `given` leaves a
    /// letter of `shape` open, the shape written with `input`, its letter before the arrow,
    /// where that is known, and a note that says what the open letter stands for.
    fn shape_mismatch(
        &mut self,
        sc: &Scope<'a>,
        passed: &Passed<'_, '_>,
        shape: Shape,
        given: &Type,
        input: Option<&Type>,
    ) {
        let open = open_shape(shape, input);
        let input = input.map_or_else(|| "A".to_owned(), ToString::to_string);
        let (letter, hint) = match shape {
            Shape::Key => (
                "K is a str, an int or a float",
                format!("return the str or number to sort by, as in name :: proc(x: {input}) -> str {{ … }}"),
            ),
            Shape::First => (
                "A and B are the types of its one parameter and the one value it returns",
                "pass a proc of one parameter that returns one value".to_owned(),
            ),
            Shape::Then => (
                "C is the type of the one value it returns",
                format!("return one value from it, as in name :: proc(y: {input}) -> str {{ … }}"),
            ),
            Shape::Each | Shape::Test => (
                "U is the type of the one value it returns",
                format!("return one value from it, as in name :: proc(x: {input}) -> str {{ … }}"),
            ),
        };
        let note = format!(
            "parameter {} of {} takes {}, where {letter}",
            passed.param.name,
            passed.shown,
            article(&open)
        );
        self.push(
            sc.file,
            Diagnostic::error(
                passed.arg.value.span,
                format!("expected {open}, found {given}"),
            )
            .note(note)
            .hint(hint),
        );
    }
}

/// The type a proc written inline is typed against where it fits `shape`, its parameter
/// `input`, `Unknown` where that is not known, which was reported: the return is `bool` for a
/// test, and for the rest left open, for its body to give. `compose`'s `f` fits no type of
/// its own, its parameter being its own.
fn open_shape_type(shape: Shape, input: Option<&Type>) -> Option<Type> {
    let (name, ret) = match shape {
        Shape::Test => ("x", Type::Bool),
        Shape::Each | Shape::Key => ("x", Type::Unknown),
        Shape::Then => ("y", Type::Unknown),
        Shape::First => return None,
    };
    Some(Type::Proc(Arc::new(ProcSig {
        params: vec![ProcParam {
            name: name.to_owned(),
            ty: input.cloned().unwrap_or(Type::Unknown),
            mutable: false,
            named_only: false,
            optional: false,
        }],
        rets: vec![ret],
    })))
}

/// `shape` with `input`, its letter before the arrow, written in where it is known:
/// `proc(x: Card) -> U`, `proc(x: A) -> B`.
fn open_shape(shape: Shape, input: Option<&Type>) -> String {
    let input = |letter: &str| input.map_or_else(|| letter.to_owned(), ToString::to_string);
    match shape {
        Shape::Each => format!("proc(x: {}) -> U", input("T")),
        Shape::Test => format!("proc(x: {}) -> bool", input("T")),
        Shape::Key => format!("proc(x: {}) -> K", input("T")),
        Shape::First => "proc(x: A) -> B".to_owned(),
        Shape::Then => format!("proc(y: {}) -> C", input("B")),
    }
}
