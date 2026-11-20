//! The std functions that run at load (reference §5.2, §14): each one's twin over the load-time
//! [`Value`], computed from the same arguments as the engine computes it, over the cores in
//! [`crate::stdcore`], [`crate::csv`] and [`crate::re`]. A twin binds its arguments as the
//! engine does, gives the value or the std error a run's call gives, and fails with the
//! fault's reason a run's call fails with, word for word. What the checker rules out, a
//! wrong count, name or type of argument, gives no value. The `fn` functions' twins run
//! the procs of the program they call through the caller's [`CallProc`].

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;

use crate::ast::BinaryOp;
use crate::csv;
use crate::float::Float;
use crate::parser::{ERR_MEMBER, OK_MEMBER};
use crate::stdcore::{self, num, path};
use crate::stdlib::{self, os_platform};

use super::{apply_binary, BoundProc, Entries, ProcRef, Value};

mod higher;

/// What a call at load reads of the machine that loads: `env.get`'s environment and
/// `os.hostname()`'s name.
pub struct LoadHost<'h> {
    /// The environment `env.get(name)` reads.
    pub env: &'h dyn Fn(&str) -> Option<String>,
    /// The machine's name, which `os.hostname()` gives.
    pub hostname: &'h dyn Fn() -> String,
}

/// Prints neither seam: the environment holds the daemon's secrets.
impl fmt::Debug for LoadHost<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadHost").finish_non_exhaustive()
    }
}

/// A call's arguments, in order, each with its name when it is named.
type Args<'a> = Vec<(Option<&'a str>, Value)>;

/// What a twin gives: `Some(Ok(value))`, `Some(Err(reason))` for a fault, or `None` for
/// arguments the checker rules out.
type Given = Option<Result<Value, String>>;

/// Runs a proc of the program, a top-level proc or an `fn.partial` of one, held as a value, on its
/// positional arguments, as an `fn` function calls it (§14.21): what it gives as a twin
/// does, `None` for a proc it cannot run.
pub type CallProc<'c> = dyn FnMut(&Value, Vec<Value>) -> Given + 'c;

/// What std function `name` of `ns` (the prelude's for `None`) gives for `args`, each
/// with its name when it is named: `Some(Ok(value))`, `Some(Err(reason))` for a fault, which
/// fails the load where it would fail a run, with the engine's reason word for word; `None`
/// for a function that does not run at load, and for arguments of the wrong count, name or
/// type, which the checker reports.
#[must_use]
pub fn call_at_load(ns: Option<&str>, name: &str, args: Args<'_>, host: &LoadHost<'_>) -> Given {
    call_with_procs_at_load(ns, name, args, host, &mut |_, _| None)
}

/// What [`call_at_load`] gives, an `fn` function running the procs of the program it is
/// passed through `call` (§14.21), and a std value or an `fn.compose` of them itself.
pub fn call_with_procs_at_load(
    ns: Option<&str>,
    name: &str,
    args: Args<'_>,
    host: &LoadHost<'_>,
    call: &mut CallProc<'_>,
) -> Given {
    if !stdlib::lookup(ns, name).is_some_and(|f| f.at_load) {
        return None;
    }
    match (ns, name) {
        (None, _) => prelude(name, args),
        (Some("env"), "get") => {
            let [Some(Value::Str(var))] = bind(args, ["name"])? else {
                return None;
            };
            Some(Ok((host.env)(&var).map_or(Value::Nil, Value::Str)))
        }
        (Some("os"), "platform") => {
            let [] = bind(args, [])?;
            Some(Ok(Value::Str(os_platform().to_owned())))
        }
        (Some("os"), "hostname") => {
            let [] = bind(args, [])?;
            Some(Ok(Value::Str((host.hostname)())))
        }
        (Some(ns @ ("int" | "float" | "bool")), _) => number(ns, name, args),
        (Some("re"), _) => re(name, args),
        (Some("math"), _) => math(name, args),
        (Some("csv"), _) => csv(name, args),
        (Some("path"), _) => path(name, args),
        (Some("str"), _) => str(name, args),
        (Some("fn"), "partial") => Some(Ok(partial(args)?)),
        (Some("fn"), _) => higher::higher(name, args, host, call),
        _ => None,
    }
}

/// `args` bound to the parameters `names` as the engine binds them: a positional argument to
/// the next parameter, a named one to its own, and `None` for a parameter left out. `None`
/// for an argument the function does not take.
fn bind<const N: usize>(args: Args<'_>, names: [&str; N]) -> Option<[Option<Value>; N]> {
    let mut bound: [Option<Value>; N] = std::array::from_fn(|_| None);
    let mut next = 0;
    for (name, value) in args {
        let at = if let Some(name) = name {
            names.iter().position(|n| *n == name)?
        } else {
            next += 1;
            next - 1
        };
        *bound.get_mut(at)? = Some(value);
    }
    Some(bound)
}

/// A prelude function's value (§14.1).
fn prelude(name: &str, args: Args<'_>) -> Given {
    let value = match name {
        "len" => {
            let [Some(x)] = bind(args, ["x"])? else {
                return None;
            };
            let len = match x {
                Value::List(items) => items.len(),
                Value::Map(entries) => entries.len(),
                // §6.7's characters are Unicode scalar values.
                Value::Str(text) => text.chars().count(),
                _ => return None,
            };
            Value::Int(i64::try_from(len).unwrap_or(i64::MAX))
        }
        // An enum key is its member's name, as a constant holds it.
        "has_key" => match bind(args, ["m", "key"])? {
            [Some(Value::Map(entries)), Some(Value::Str(key))] => {
                Value::Bool(entries.contains_key(&key))
            }
            _ => return None,
        },
        // An item equals `x` by `==` (§6.3), the operator the engine applies.
        "contains" => match bind(args, ["xs", "x"])? {
            [Some(Value::List(items)), Some(x)] => {
                Value::Bool(items.iter().any(|item| equal(&x, item)))
            }
            _ => return None,
        },
        "sort" => match bind(args, ["xs"])? {
            [Some(Value::List(items))] => Value::List(sorted(items)?),
            _ => return None,
        },
        "reverse" => match bind(args, ["xs"])? {
            [Some(Value::List(mut items))] => {
                items.reverse();
                Value::List(items)
            }
            _ => return None,
        },
        "slice" => slice(args)?,
        "unique" => match bind(args, ["xs"])? {
            [Some(Value::List(items))] => Value::List(unique(items)),
            _ => return None,
        },
        "keys" => match bind(args, ["m"])? {
            [Some(Value::Map(entries))] => Value::List(
                entries
                    .into_iter()
                    .map(|(key, _)| Value::Str(key))
                    .collect(),
            ),
            _ => return None,
        },
        "values" => match bind(args, ["m"])? {
            [Some(Value::Map(entries))] => {
                Value::List(entries.into_iter().map(|(_, value)| value).collect())
            }
            _ => return None,
        },
        "float" => match bind(args, ["x"])? {
            [Some(Value::Int(n))] => Value::Float(Float::from_int(n)),
            _ => return None,
        },
        "int" => match bind(args, ["x"])? {
            [Some(Value::Float(f))] => match f.to_int() {
                Some(n) => Value::Int(n),
                None => return Some(Err(format!("int: {f} is outside the 64-bit integer range"))),
            },
            _ => return None,
        },
        "fail" => {
            return match bind(args, ["reason"])? {
                [None] => Some(Err("failed".to_owned())),
                [Some(Value::Str(reason))] => Some(Err(reason)),
                _ => None,
            }
        }
        _ => return None,
    };
    Some(Ok(value))
}

/// `slice(xs, from, ~to)` (§14.1): the items of a list, or the characters of a string, from
/// `from` up to `to`, each index clamped to its length.
fn slice(args: Args<'_>) -> Option<Value> {
    let [xs, from, to] = bind(args, ["xs", "from", "to"])?;
    let Some(Value::Int(from)) = from else {
        return None;
    };
    let to = match to {
        None | Some(Value::Nil) => None,
        Some(Value::Int(to)) => Some(to),
        Some(_) => return None,
    };
    Some(match xs? {
        Value::List(mut items) => {
            let range = stdcore::clamp_range(items.len(), from, to);
            Value::List(items.drain(range).collect())
        }
        Value::Str(text) => {
            let range = stdcore::clamp_range(text.chars().count(), from, to);
            Value::Str(text.chars().skip(range.start).take(range.len()).collect())
        }
        _ => return None,
    })
}

/// `fn.partial(p, name=value, …)` (§8.6): proc `p` with each parameter written after it set
/// to its value, the first of a name written twice kept.
fn partial(args: Args<'_>) -> Option<Value> {
    let mut proc: Option<ProcRef> = None;
    let mut values = Vec::with_capacity(args.len());
    for (name, value) in args {
        match (name, value) {
            (Some(name), value) => values.push((name.to_owned(), value)),
            (None, Value::Proc(p)) if proc.is_none() => proc = Some(p),
            (None, _) => return None,
        }
    }
    Some(Value::Bound(Box::new(BoundProc {
        proc: proc?,
        values: Entries::first_wins(values),
    })))
}

/// Whether `x` equals `item` by `==` (§6.3).
fn equal(x: &Value, item: &Value) -> bool {
    apply_binary(BinaryOp::Eq, x.clone(), item.clone()) == Ok(Some(Value::Bool(true)))
}

/// `sort`'s answer (§14.1): strings in byte-wise order, ints and floats from least to
/// greatest. The sort is stable, so `-0.0` and `0.0`, which are equal, keep their order.
/// `None` for a list of anything else, or of two kinds, which the checker rules out.
fn sorted(mut items: Vec<Value>) -> Option<Vec<Value>> {
    if !orderable(&items) {
        return None;
    }
    items.sort_by(|a, b| order(a, b).unwrap_or(Ordering::Equal));
    Some(items)
}

/// `fn.sort_by`'s answer (§14.21): `items` in the order [`sorted`] gives `keys`, the key of
/// each item at its index, items with equal keys keeping their order. `None` for keys
/// `sort` cannot order, which the checker rules out.
fn sorted_by(items: Vec<Value>, keys: Vec<Value>) -> Option<Vec<Value>> {
    if !orderable(&keys) || keys.len() != items.len() {
        return None;
    }
    let mut pairs: Vec<(Value, Value)> = keys.into_iter().zip(items).collect();
    pairs.sort_by(|(a, _), (b, _)| order(a, b).unwrap_or(Ordering::Equal));
    Some(pairs.into_iter().map(|(_, item)| item).collect())
}

/// How `sort` orders `a` before or after `b` (§14.1): two strings byte-wise, two ints or two
/// floats by value; `None` for any other pair.
fn order(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Float(a), Value::Float(b)) => Some(a.cmp(b)),
        (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

/// Whether [`order`] orders every pair of `items`: they are all strings, all ints or all
/// floats, or there are none.
fn orderable(items: &[Value]) -> bool {
    items
        .first()
        .is_none_or(|first| items.iter().all(|item| order(first, item).is_some()))
}

/// `unique`'s answer (§14.1): `items` without repeats, the first of each kept in order. A
/// repeat is an item `==` one kept (§6.3), as for `contains`.
fn unique(items: Vec<Value>) -> Vec<Value> {
    let (mut texts, mut ints) = (BTreeSet::new(), BTreeSet::new());
    let mut kept: Vec<Value> = Vec::with_capacity(items.len());
    for item in items {
        let fresh = match &item {
            Value::Str(text) => texts.insert(text.clone()),
            Value::Int(n) => ints.insert(*n),
            _ => !kept.iter().any(|k| equal(&item, k)),
        };
        if fresh {
            kept.push(item);
        }
    }
    kept
}

/// A number or bool package's call (§14.9): a parse's result, or the text `#{…}` gives.
fn number(ns: &str, name: &str, args: Args<'_>) -> Given {
    let value = match (ns, name) {
        ("int", "from_str") => {
            let [text] = bind(args, ["s"])?;
            parsed(num::parse_int(&string(text)?).map(Value::Int))
        }
        ("float", "from_str") => {
            let [text] = bind(args, ["s"])?;
            parsed(num::parse_float(&string(text)?).map(Value::Float))
        }
        ("bool", "from_str") => {
            let [text] = bind(args, ["s"])?;
            parsed(num::parse_bool(&string(text)?).map(Value::Bool))
        }
        ("bool", "parse_str") => {
            let [text] = bind(args, ["s"])?;
            num::parse_flag(&string(text)?).map_or(Value::Nil, Value::Bool)
        }
        ("int", "to_str") => match bind(args, ["n"])? {
            [Some(n @ Value::Int(_))] => Value::Str(n.interp_text()?),
            _ => return None,
        },
        ("float", "to_str") => match bind(args, ["x"])? {
            [Some(x @ Value::Float(_))] => Value::Str(x.interp_text()?),
            _ => return None,
        },
        ("bool", "to_str") => match bind(args, ["b"])? {
            [Some(b @ Value::Bool(_))] => Value::Str(b.interp_text()?),
            _ => return None,
        },
        _ => return None,
    };
    Some(Ok(value))
}

/// An `re` call's result (§14.14): `.ok` of its value, or `.err` of an `re.Error` whose
/// `message` says why the pattern is invalid.
#[cfg(not(target_family = "wasm"))]
fn re(name: &str, args: Args<'_>) -> Given {
    use crate::re;
    let found = match name {
        "match" => {
            let [pattern, text] = bind(args, ["pattern", "s"])?;
            re::is_match(&string(pattern)?, &string(text)?).map(Value::Bool)
        }
        "find_all" => {
            let [pattern, text] = bind(args, ["pattern", "s"])?;
            re::find_all(&string(pattern)?, &string(text)?).map(strings_value)
        }
        "replace" => {
            let [pattern, text, replacement] = bind(args, ["pattern", "s", "replacement"])?;
            let (pattern, text) = (string(pattern)?, string(text)?);
            re::replace(&pattern, &text, &string(replacement)?).map(Value::Str)
        }
        _ => return None,
    };
    Some(Ok(outcome(found.map_err(message))))
}

#[cfg(target_family = "wasm")]
fn re(_: &str, _: Args<'_>) -> Given {
    None
}

/// A `math` call's value (§14.15), or the fault of why it has none, named for the function.
fn math(name: &str, args: Args<'_>) -> Given {
    let done = match name {
        "round" => {
            let [x, places] = bind(args, ["x", "places"])?;
            let places = match places {
                None => 0,
                Some(Value::Int(n)) => n,
                Some(_) => return None,
            };
            stdcore::math::round(float(x)?, places).map(Value::Float)
        }
        "floor" => {
            let [x] = bind(args, ["x"])?;
            stdcore::math::floor(float(x)?).map(Value::Float)
        }
        "ceil" => {
            let [x] = bind(args, ["x"])?;
            stdcore::math::ceil(float(x)?).map(Value::Float)
        }
        "pow" => {
            let [x, y] = bind(args, ["x", "y"])?;
            stdcore::math::pow(float(x)?, float(y)?).map(Value::Float)
        }
        "abs" => match bind(args, ["x"])? {
            [Some(Value::Int(n))] => n
                .checked_abs()
                .map(Value::Int)
                .ok_or_else(|| "integer overflow".to_owned()),
            [Some(Value::Float(f))] => stdcore::math::finite(f.get().abs()).map(Value::Float),
            _ => return None,
        },
        "sum" => {
            let [xs, zero] = bind(args, ["xs", "zero"])?;
            sum(numbers(xs)?, zero)?
        }
        "min" | "max" => {
            let [xs] = bind(args, ["xs"])?;
            let beats = if name == "min" {
                BinaryOp::Lt
            } else {
                BinaryOp::Gt
            };
            extreme(numbers(xs)?, beats)?
        }
        _ => return None,
    };
    Some(done.map_err(|reason| format!("math.{name}: {reason}")))
}

/// The items of `xs` added from left to right as `+` adds them; `zero` when there are none,
/// the zero of the list's item type, which the IR hands a run's call and a call at load reads
/// off the type the list is written with. With no `zero` it is `0`, as the engine's.
fn sum(xs: Vec<Value>, zero: Option<Value>) -> Option<Result<Value, String>> {
    let mut items = xs.into_iter();
    let Some(mut total) = items.next() else {
        return Some(Ok(zero.unwrap_or(Value::Int(0))));
    };
    for item in items {
        total = match apply_binary(BinaryOp::Add, total, item) {
            Ok(Some(sum)) => sum,
            Ok(None) => return None,
            Err(fault) => return Some(Err(fault.message().to_owned())),
        };
    }
    Some(Ok(total))
}

/// The first item of `xs` that no later item beats by `beats`: `<` for the least, `>` for
/// the greatest; the fault of an empty `xs`, which has neither.
fn extreme(xs: Vec<Value>, beats: BinaryOp) -> Option<Result<Value, String>> {
    let mut items = xs.into_iter();
    let Some(mut best) = items.next() else {
        return Some(Err("the list is empty".to_owned()));
    };
    for item in items {
        match apply_binary(beats, item.clone(), best.clone()) {
            Ok(Some(Value::Bool(true))) => best = item,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
    Some(Ok(best))
}

/// A `csv` call's value (§14.16): a decoder's rows, or the `csv.Error` of where the text is
/// not CSV; `encode`'s text. A separator the call cannot take is a fault, named for the
/// function.
fn csv(name: &str, args: Args<'_>) -> Given {
    let first = if name == "encode" { "rows" } else { "text" };
    let [value, sep] = bind(args, [first, "sep"])?;
    let sep = match sep {
        None => ',',
        sep => match csv::separator(&string(sep)?) {
            Ok(sep) => sep,
            Err(reason) => return Some(Err(format!("csv.{name}: {reason}"))),
        },
    };
    let rows = match name {
        "encode" => return Some(Ok(Value::Str(csv::encode(&string_rows(value)?, sep)))),
        "decode" => csv::decode(&string(value)?, sep).map(|maps| {
            maps.into_iter()
                .map(|map| Value::Map(map.into_iter().map(|(k, v)| (k, Value::Str(v))).collect()))
                .collect()
        }),
        "decode_rows" => csv::decode_rows(&string(value)?, sep)
            .map(|rows| rows.into_iter().map(strings_value).collect()),
        _ => return None,
    };
    Some(Ok(outcome(rows.map(Value::List).map_err(|err| {
        Entries::from([
            ("message".to_owned(), Value::Str(err.message)),
            ("line".to_owned(), Value::Int(err.line)),
            ("column".to_owned(), Value::Int(err.column)),
        ])
    }))))
}

/// A `path` call's value (§14.18): a path joined or taken apart as text.
fn path(name: &str, args: Args<'_>) -> Given {
    let text = match name {
        "join" => {
            let [parts] = bind(args, ["parts"])?;
            path::join(&strings(parts)?)
        }
        "base" | "dir" | "ext" => {
            let [p] = bind(args, ["p"])?;
            let p = string(p)?;
            match name {
                "base" => path::base(&p),
                "dir" => path::dir(&p),
                _ => path::ext(&p),
            }
        }
        _ => return None,
    };
    Some(Ok(Value::Str(text)))
}

/// A `str` call's value (§14.19): text split, joined, trimmed, replaced, searched or changed
/// in case.
fn str(name: &str, args: Args<'_>) -> Given {
    let value = match name {
        "join" => {
            let [xs, sep] = bind(args, ["xs", "sep"])?;
            Value::Str(strings(xs)?.join(&string(sep)?))
        }
        "replace" => {
            let [s, old, new] = bind(args, ["s", "old", "new"])?;
            let (s, old) = (string(s)?, string(old)?);
            Value::Str(s.replace(&old, &string(new)?))
        }
        "split" | "contains" | "starts_with" | "ends_with" => {
            let second = match name {
                "split" => "sep",
                "contains" => "sub",
                "starts_with" => "prefix",
                _ => "suffix",
            };
            let [s, other] = bind(args, ["s", second])?;
            let (s, other) = (string(s)?, string(other)?);
            match name {
                "split" => strings_value(stdcore::str::split(&s, &other)),
                "contains" => Value::Bool(s.contains(&other)),
                "starts_with" => Value::Bool(s.starts_with(&other)),
                _ => Value::Bool(s.ends_with(&other)),
            }
        }
        "lines" | "trim" | "trim_start" | "trim_end" | "lower" | "upper" => {
            let [s] = bind(args, ["s"])?;
            let s = string(s)?;
            match name {
                "lines" => strings_value(stdcore::str::lines(&s)),
                "trim" => Value::Str(s.trim().to_owned()),
                "trim_start" => Value::Str(s.trim_start().to_owned()),
                "trim_end" => Value::Str(s.trim_end().to_owned()),
                "lower" => Value::Str(s.to_lowercase()),
                _ => Value::Str(s.to_uppercase()),
            }
        }
        "sha256" => {
            let [text] = bind(args, ["text"])?;
            Value::Str(stdcore::hash::sha256_text(&string(text)?))
        }
        _ => return None,
    };
    Some(Ok(value))
}

/// A std call's `result[T, E]` (§5.4): `.ok` of the value it gave, or `.err` of its package's
/// error, of these fields, of why it failed.
fn outcome(result: Result<Value, Entries>) -> Value {
    let (name, value) = match result {
        Ok(value) => (OK_MEMBER, value),
        Err(fields) => (ERR_MEMBER, Value::Error(fields)),
    };
    Value::Member {
        name: name.to_owned(),
        values: vec![value],
    }
}

/// A parse's result (§14.9): `.ok` of the value, or `.err` of an `int.Error`, a `float.Error`
/// or a `bool.Error` whose `message` is the bare reason.
fn parsed(value: Result<Value, &'static str>) -> Value {
    outcome(value.map_err(|reason| message(reason.to_owned())))
}

/// The fields of a std error that holds only its `message`.
fn message(message: String) -> Entries {
    Entries::from([("message".to_owned(), Value::Str(message))])
}

/// A string argument.
fn string(value: Option<Value>) -> Option<String> {
    match value? {
        Value::Str(text) => Some(text),
        _ => None,
    }
}

/// A float argument.
fn float(value: Option<Value>) -> Option<Float> {
    match value? {
        Value::Float(x) => Some(x),
        _ => None,
    }
}

/// A `list[str]` argument: its items.
fn strings(value: Option<Value>) -> Option<Vec<String>> {
    let Value::List(items) = value? else {
        return None;
    };
    items.into_iter().map(|item| string(Some(item))).collect()
}

/// A `list[list[str]]` argument: its rows of fields.
fn string_rows(value: Option<Value>) -> Option<Vec<Vec<String>>> {
    let Value::List(rows) = value? else {
        return None;
    };
    rows.into_iter().map(|row| strings(Some(row))).collect()
}

/// A `list[int]` or `list[float]` argument: its items, each a number.
fn numbers(value: Option<Value>) -> Option<Vec<Value>> {
    let Value::List(items) = value? else {
        return None;
    };
    items
        .iter()
        .all(|item| matches!(item, Value::Int(_) | Value::Float(_)))
        .then_some(items)
}

/// `items` as a list of strings.
fn strings_value(items: Vec<String>) -> Value {
    Value::List(items.into_iter().map(Value::Str).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call at load of `ns.name` with `args`, over an empty environment and a host named
    /// `afkd-test-host`.
    fn call(ns: Option<&str>, name: &str, args: Args<'_>) -> Given {
        let host = LoadHost {
            env: &|_| None,
            hostname: &|| "afkd-test-host".to_owned(),
        };
        call_at_load(ns, name, args, &host)
    }

    fn text(s: &str) -> Value {
        Value::Str(s.to_owned())
    }

    fn float(v: f64) -> Value {
        Value::Float(Float::new(v).unwrap())
    }

    #[test]
    fn sorted_by_orders_items_by_their_keys_and_keeps_ties_in_order() {
        let items = vec![
            text("web — 日本"),
            text("api"),
            text("web docs"),
            text("cli"),
        ];
        let keys = vec![float(9.0), float(3.0), float(9.0), float(-1.0)];
        let sorted = sorted_by(items, keys);
        let cli_first = vec![
            text("cli"),
            text("api"),
            text("web — 日本"),
            text("web docs"),
        ];
        assert_eq!(sorted, Some(cli_first));
        assert_eq!(sorted_by(Vec::new(), Vec::new()), Some(Vec::new()));
        let mixed = vec![Value::Int(1), text("1")];
        assert_eq!(sorted_by(vec![text("a"), text("b")], mixed), None);
        assert_eq!(sorted_by(vec![text("a")], vec![Value::Bool(true)]), None);
    }

    #[test]
    fn len_counts_items_entries_and_characters() {
        let list = Value::List(vec![Value::Int(1), Value::Int(2)]);
        let map = Value::Map(Entries::first_wins(vec![("a".to_owned(), Value::Nil)]));
        assert_eq!(
            call(None, "len", vec![(None, list)]),
            Some(Ok(Value::Int(2))),
            "a list's items"
        );
        assert_eq!(
            call(None, "len", vec![(None, map)]),
            Some(Ok(Value::Int(1))),
            "a map's entries"
        );
        assert_eq!(
            call(None, "len", vec![(None, text("日本 ✓"))]),
            Some(Ok(Value::Int(4))),
            "a string's characters"
        );
        assert_eq!(
            call(None, "len", vec![(None, Value::Int(3))]),
            None,
            "an int has no length"
        );
    }

    #[test]
    fn contains_compares_by_the_operator() {
        let floats = Value::List(vec![float(-0.0)]);
        assert_eq!(
            call(None, "contains", vec![(None, floats), (None, float(0.0))]),
            Some(Ok(Value::Bool(true))),
            "-0.0 == 0.0, as the operator has it"
        );
        let words = Value::List(vec![text("blog")]);
        assert_eq!(
            call(None, "contains", vec![(None, words), (None, text("web"))]),
            Some(Ok(Value::Bool(false))),
            "no item equals it"
        );
    }

    #[test]
    fn has_key_reads_a_maps_keys() {
        let map = || {
            Value::Map(Entries::first_wins(vec![(
                "blog".to_owned(),
                Value::Int(1),
            )]))
        };
        assert_eq!(
            call(None, "has_key", vec![(None, map()), (None, text("blog"))]),
            Some(Ok(Value::Bool(true))),
            "a key it holds"
        );
        assert_eq!(
            call(None, "has_key", vec![(None, map()), (None, text("web-ui"))]),
            Some(Ok(Value::Bool(false))),
            "a key it lacks"
        );
    }

    #[test]
    fn arguments_bind_by_position_and_by_name() {
        let xs = Value::List((0..5).map(Value::Int).collect());
        assert_eq!(
            call(
                None,
                "slice",
                vec![
                    (None, xs),
                    (None, Value::Int(1)),
                    (Some("to"), Value::Int(3))
                ]
            ),
            Some(Ok(Value::List(vec![Value::Int(1), Value::Int(2)]))),
            "slice(xs, 1, to=3)"
        );
        assert_eq!(
            call(
                Some("math"),
                "round",
                vec![(None, float(2.675)), (Some("places"), Value::Int(2))]
            ),
            Some(Ok(float(2.68))),
            "math.round(x, places=2)"
        );
        let rows = |fields: &[&str]| Value::List(fields.iter().map(|f| text(f)).collect());
        assert_eq!(
            call(
                Some("csv"),
                "decode_rows",
                vec![(None, text("a;日本\n")), (Some("sep"), text(";"))]
            ),
            Some(Ok(outcome(Ok(Value::List(vec![rows(&["a", "日本"])]))))),
            "csv.decode_rows(t, sep=\";\")"
        );
        assert_eq!(
            call(
                Some("str"),
                "lower",
                vec![(Some("s"), text("ÅSA")), (Some("x"), text("y"))]
            ),
            None,
            "a parameter the function does not have"
        );
        assert_eq!(
            call(Some("os"), "platform", vec![(None, text("x"))]),
            None,
            "an argument past the parameters"
        );
    }

    #[test]
    fn a_function_that_does_not_run_at_load_gives_nothing() {
        assert_eq!(call(Some("time"), "now", Vec::new()), None);
        assert_eq!(call(Some("path"), "abs", vec![(None, text("x"))]), None);
        assert_eq!(call(None, "sh", vec![(None, text("date"))]), None);
        assert_eq!(
            call(Some("fs"), "agent", Vec::new()),
            None,
            "no such function"
        );
    }

    #[test]
    fn an_empty_sum_gives_the_zero_it_is_passed() {
        let empty = || Value::List(Vec::new());
        assert_eq!(
            call(Some("math"), "sum", vec![(None, empty())]),
            Some(Ok(Value::Int(0))),
            "the engine's zero when none is passed"
        );
        assert_eq!(
            call(
                Some("math"),
                "sum",
                vec![(None, empty()), (Some("zero"), float(0.0))]
            ),
            Some(Ok(float(0.0))),
            "the zero the IR hands a run's call"
        );
        assert_eq!(
            call(
                Some("math"),
                "sum",
                vec![(None, Value::List(vec![Value::Int(1250), Value::Int(87)]))]
            ),
            Some(Ok(Value::Int(1337))),
            "a list with items needs no zero"
        );
    }

    #[test]
    fn fail_and_partial_give_what_a_run_gives() {
        assert_eq!(
            call(None, "fail", vec![(None, text("日本 ✓"))]),
            Some(Err("日本 ✓".to_owned()))
        );
        assert_eq!(
            call(None, "fail", Vec::new()),
            Some(Err("failed".to_owned()))
        );
        let notify = || Value::Proc(ProcRef::Named("notify".to_owned()));
        assert_eq!(
            call(
                Some("fn"),
                "partial",
                vec![(None, notify()), (Some("via"), text("pager — 日本"))]
            ),
            Some(Ok(Value::Bound(Box::new(BoundProc {
                proc: ProcRef::Named("notify".to_owned()),
                values: Entries::from([("via".to_owned(), text("pager — 日本"))]),
            }))))
        );
        assert_eq!(
            call(
                Some("fn"),
                "partial",
                vec![(None, notify()), (None, notify())]
            ),
            None,
            "fn.partial sets parameters by name only"
        );
    }
}
