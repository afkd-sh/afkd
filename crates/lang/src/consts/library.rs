//! The std functions that run at load (reference §5.2, §14): each one's twin over the load-time
//! [`Value`], computed from the same arguments as the engine computes it, over the cores in
//! [`crate::stdcore`], [`crate::csv`], [`crate::json`] and [`crate::re`]. A twin binds its
//! arguments as the engine does, gives the value or the std error a run's call gives, and
//! fails with the fault's reason a run's call fails with, word for word. What the checker
//! rules out, a wrong count, name or type of argument, gives no value. The `list` functions
//! that take a proc, and `fn.compose`, run the procs of the program they call through the
//! caller's [`CallProc`].

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;

use crate::ast::BinaryOp;
use crate::csv;
use crate::float::Float;
use crate::json;
use crate::parser::{result_member, ERR_MEMBER, OK_MEMBER};
use crate::reply::ReplyShape;
use crate::stdcore::{self, num, path};
use crate::stdlib::{self, os_platform};
use crate::triggers::WEEKDAY_TOKENS;

use super::{apply_binary, BoundProc, Entries, ProcRef, Value, UNIX_SECONDS};

mod higher;

/// The zone's calendar a call at load reads (§14.8): the daemon's, which the engine's
/// `UnixClock` reads at run time, so a call at load and a run's call compute alike. Each
/// `seconds` it takes lies in [`UNIX_SECONDS`].
pub trait Zone {
    /// Second `seconds` as RFC 3339 in the zone, its offset always numeric: `+00:00` in UTC,
    /// never `Z`.
    fn rfc3339(&self, seconds: i64) -> String;

    /// Second `seconds` written by the strftime `layout`; a `%` that names no conversion is
    /// written as it is.
    fn format(&self, seconds: i64, layout: &str) -> String;

    /// The second `text` names when read by the strptime `layout`, in the zone when `text`
    /// gives no offset or zone of its own.
    ///
    /// # Errors
    ///
    /// Why `text` does not match `layout`, or names no date.
    fn parse(&self, text: &str, layout: &str) -> Result<i64, String>;

    /// The zone's day of the week at second `seconds`, `0` for Monday to `6` for Sunday.
    fn weekday(&self, seconds: i64) -> u8;
}

/// What a call at load reads of the machine that loads: `env.get`'s environment,
/// `os.hostname()`'s name and the zone the `time` calculators read.
pub struct LoadHost<'h> {
    /// The environment `env.get(name)` reads.
    pub env: &'h dyn Fn(&str) -> Option<String>,
    /// The machine's name, which `os.hostname()` gives.
    pub hostname: &'h dyn Fn() -> String,
    /// The daemon's zone, which `time.format`, `weekday` and `parse` and the text of a time
    /// read. `None` where there is none, as in the site's checker: those calls give no value,
    /// and a time has no text.
    pub zone: Option<&'h dyn Zone>,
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
/// positional arguments, as a `list` function calls it (§14.24): what it gives as a twin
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

/// What [`call_at_load`] gives, a `list` function that takes a proc running the procs of the
/// program it is passed through `call` (§14.24), and a std value or an `fn.compose` of them
/// itself.
/// `json.encode`, which reads a struct's declared fields, is [`json_encode_at_load`]'s, and
/// `json.decode`, which reads a shape, [`json_decode_at_load`]'s, so this gives `None` for
/// them.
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
        (Some("time"), _) => time(name, args, host),
        (Some(ns @ ("int" | "float" | "bool")), _) => number(ns, name, args),
        // The text `duration.to_str(d)` gives (§14.27).
        (Some("duration"), "to_str") => match bind(args, ["d"])? {
            [Some(d @ Value::Duration(_))] => Some(Ok(Value::Str(d.interp_text()?))),
            _ => None,
        },
        (Some("re"), _) => re(name, args),
        (Some("math"), _) => math(name, args),
        (Some("csv"), _) => csv(name, args),
        (Some("path"), _) => path(name, args),
        (Some("str"), _) => str(name, args),
        (Some("fn"), "partial") => Some(Ok(partial(args)?)),
        (Some("fn"), "compose")
        | (Some("list"), "map" | "filter" | "any" | "all" | "find" | "sort_by") => {
            higher::higher(name, args, host, call)
        }
        // `list.push` and `map.delete` change a variable, so they never run at load and the
        // guard above ends them.
        (Some("list"), _) => list(name, args),
        (Some("map"), _) => map(name, args),
        (Some("result"), "is_ok" | "is_err") => result_check(name, args),
        _ => None,
    }
}

/// What `json.encode(value, ~indent)` gives for `args` (§14.10): the text a run writes, a
/// `Value::Str`, or `None` for a value that is not JSON data and for arguments the checker
/// rules out. `fields` gives the declared field names, in order, of the struct whose
/// qualified identity (§3.6) it is given, since a load-time struct keeps its fields
/// byte-wise and has no type to read them from.
#[must_use]
pub fn json_encode_at_load(args: Args<'_>, fields: &dyn Fn(&str) -> Option<Vec<String>>) -> Given {
    let [Some(value), indent] = bind(args, ["value", "indent"])? else {
        return None;
    };
    let indent = match indent {
        None => false,
        Some(Value::Bool(indent)) => indent,
        Some(_) => return None,
    };
    Some(Ok(Value::Str(json::encode_value(&value, indent, fields)?)))
}

/// What `json.decode[T](text)` gives for `args` (§14.10): `Ok` of the text read as `shape`, the
/// shape of `T`, or `Err` of a `json.Error` holding the `message` and the `path` of where it
/// falls short, as a run's call gives them. `identities` names each of `shape.structs`, by
/// index, so a struct is a named [`Value::Struct`]. `None` for arguments the checker rules out.
#[must_use]
pub fn json_decode_at_load(args: Args<'_>, shape: &ReplyShape, identities: &[String]) -> Given {
    let [Some(Value::Str(text))] = bind(args, ["text"])? else {
        return None;
    };
    Some(Ok(outcome(
        json::decode(&text, shape, Some(identities)).map_err(|misfit| {
            Entries::from([
                ("message".to_owned(), Value::Str(misfit.message)),
                ("path".to_owned(), Value::Str(misfit.path)),
            ])
        }),
    )))
}

/// `args` bound to the parameters `names` as the engine binds them: a positional argument to
/// the next parameter, a named one to its own, and `None` for a parameter left out. `None`
/// for an argument the function does not take.
pub(super) fn bind<const N: usize>(args: Args<'_>, names: [&str; N]) -> Option<[Option<Value>; N]> {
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

/// A prelude function's value (§14.2).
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
        // The `Ok` value of a result, or `nil` for an `Err` (§3.5).
        "ok" => match bind(args, ["r"])? {
            [Some(Value::Member { name, mut values })] if values.len() == 1 => match &*name {
                OK_MEMBER => values.pop()?,
                ERR_MEMBER => Value::Nil,
                _ => return None,
            },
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

/// The `from` and `to` of `slice`'s arguments, `to` as `None` when it is left out or `nil`.
fn slice_range(from: Option<&Value>, to: Option<&Value>) -> Option<(i64, Option<i64>)> {
    let Some(&Value::Int(from)) = from else {
        return None;
    };
    let to = match to {
        None | Some(Value::Nil) => None,
        Some(&Value::Int(to)) => Some(to),
        Some(_) => return None,
    };
    Some((from, to))
}

/// `list.slice(xs, from, ~to)` (§14.24): the items of a list from `from` up to `to`, each
/// index clamped to its length.
fn list_slice(args: Args<'_>) -> Option<Value> {
    let [xs, from, to] = bind(args, ["xs", "from", "to"])?;
    let (from, to) = slice_range(from.as_ref(), to.as_ref())?;
    let Some(Value::List(mut items)) = xs else {
        return None;
    };
    let range = stdcore::clamp_range(items.len(), from, to);
    Some(Value::List(items.drain(range).collect()))
}

/// `str.slice(s, from, ~to)` (§14.19): the characters of a string from `from` up to `to`,
/// each index clamped to its length in characters.
fn str_slice(args: Args<'_>) -> Option<Value> {
    let [s, from, to] = bind(args, ["s", "from", "to"])?;
    let (from, to) = slice_range(from.as_ref(), to.as_ref())?;
    let text = string(s)?;
    let range = stdcore::clamp_range(text.chars().count(), from, to);
    Some(Value::Str(
        text.chars().skip(range.start).take(range.len()).collect(),
    ))
}

/// A `list` call's value (§14.24): an item looked for, a list sorted, reversed, cut or
/// made unique, or two joined. `list.push` changes a variable and never runs at load.
fn list(name: &str, args: Args<'_>) -> Given {
    let value = match name {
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
        "slice" => list_slice(args)?,
        "unique" => match bind(args, ["xs"])? {
            [Some(Value::List(items))] => Value::List(unique(items)),
            _ => return None,
        },
        "concat" => match bind(args, ["a", "b"])? {
            [Some(Value::List(mut items)), Some(Value::List(more))] => {
                items.extend(more);
                Value::List(items)
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(Ok(value))
}

/// A `map` call's value (§14.25): a map's keys or values, or whether it holds a key.
/// `map.delete` changes a variable and never runs at load.
fn map(name: &str, args: Args<'_>) -> Given {
    let value = match name {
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
        // An enum key is its member's name, as a constant holds it.
        "has_key" => match bind(args, ["m", "key"])? {
            [Some(Value::Map(entries)), Some(Value::Str(key))] => {
                Value::Bool(entries.contains_key(&key))
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(Ok(value))
}

/// `result.is_ok(r)` and `result.is_err(r)` (§14.26): whether `r` is an `Ok` or an `Err`.
fn result_check(name: &str, args: Args<'_>) -> Given {
    let [Some(Value::Member { name: member, .. })] = bind(args, ["r"])? else {
        return None;
    };
    let is_ok = result_member(&member)?;
    Some(Ok(Value::Bool(is_ok == (name == "is_ok"))))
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

/// `list.sort_by`'s answer (§14.24): `items` in the order [`sorted`] gives `keys`, the key of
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

/// A number or bool package's call (§14.9): a parse's result, or the text of a number or bool.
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

/// An `re` call's result (§14.14): `Ok` of its value, or `Err` of an `re.Error` whose
/// `message` says why the pattern is invalid.
#[cfg(not(target_family = "wasm"))]
fn re(name: &str, args: Args<'_>) -> Given {
    use crate::re;
    let found = match name {
        "match" => {
            let [text, pattern] = bind(args, ["s", "pattern"])?;
            re::is_match(&string(pattern)?, &string(text)?).map(Value::Bool)
        }
        "find_all" => {
            let [text, pattern] = bind(args, ["s", "pattern"])?;
            re::find_all(&string(pattern)?, &string(text)?).map(strings_value)
        }
        "replace" => {
            let [text, pattern, replacement] = bind(args, ["s", "pattern", "replacement"])?;
            let (pattern, text) = (string(pattern)?, string(text)?);
            re::replace(&pattern, &text, &string(replacement)?).map(Value::Str)
        }
        _ => return None,
    };
    Some(Ok(outcome(found.map_err(message))))
}

/// An `re` call in the site's checker, which compiles no pattern (see [`crate::re`]): no
/// value, as the checker leaves a pattern's compile to `afk validate`.
#[cfg(target_family = "wasm")]
fn re(_: &str, _: Args<'_>) -> Given {
    None
}

/// A `time` call's value (§14.8): the calculators, which read no clock. A time made holds the
/// zone's RFC 3339 text of its second, when the load has a zone. `time.format`, `weekday` and
/// `parse` read the zone's calendar, so they give no value without one.
fn time(name: &str, args: Args<'_>, host: &LoadHost<'_>) -> Given {
    let made = |unix: i64| Value::Time {
        unix,
        text: host.zone.map(|zone| zone.rfc3339(unix)),
    };
    let value = match name {
        "to_unix" => {
            let [Some(Value::Time { unix, .. })] = bind(args, ["t"])? else {
                return None;
            };
            Value::Int(unix)
        }
        "from_unix" => {
            let [Some(Value::Int(seconds))] = bind(args, ["seconds"])? else {
                return None;
            };
            if !UNIX_SECONDS.contains(&seconds) {
                let (first, last) = UNIX_SECONDS.into_inner();
                return Some(Err(format!(
                    "time.from_unix's seconds must be {first} to {last}, not {seconds}"
                )));
            }
            made(seconds)
        }
        "add" => {
            let [Some(Value::Time { unix, .. }), Some(Value::Duration(d))] =
                bind(args, ["t", "d"])?
            else {
                return None;
            };
            // A duration moves a time by its whole seconds, rounded down.
            let moved = i128::from(unix) + i128::from(d.div_euclid(1000));
            let Some(unix) = i64::try_from(moved)
                .ok()
                .filter(|unix| UNIX_SECONDS.contains(unix))
            else {
                let (first, last) = UNIX_SECONDS.into_inner();
                return Some(Err(format!(
                    "time.add's result must be {first} to {last} seconds, not {moved}"
                )));
            };
            made(unix)
        }
        "weekday" => {
            let [Some(Value::Time { unix, .. })] = bind(args, ["t"])? else {
                return None;
            };
            let zone = host.zone?;
            Value::Str(WEEKDAY_TOKENS[usize::from(zone.weekday(unix))].to_owned())
        }
        "format" => {
            let [Some(Value::Time { unix, .. }), Some(Value::Str(layout))] =
                bind(args, ["t", "layout"])?
            else {
                return None;
            };
            Value::Str(host.zone?.format(unix, &layout))
        }
        // The text `time.to_str(t)` gives (§14.8): the zone's RFC 3339 reading of the second,
        // which a time made here holds already.
        "to_str" => {
            let [Some(Value::Time { unix, text })] = bind(args, ["t"])? else {
                return None;
            };
            Value::Str(match text {
                Some(text) => text,
                None => host.zone?.rfc3339(unix),
            })
        }
        "parse" => {
            let [Some(Value::Str(text)), Some(Value::Str(layout))] =
                bind(args, ["text", "layout"])?
            else {
                return None;
            };
            let zone = host.zone?;
            // The text is read trimmed, and quoted as it was given.
            outcome(match zone.parse(text.trim(), &layout) {
                Ok(seconds) => Ok(made(seconds)),
                Err(reason) => Err(message(format!(
                    "cannot read {text:?} as {layout:?}: {reason}"
                ))),
            })
        }
        _ => return None,
    };
    Some(Ok(value))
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

/// A `str` call's value (§14.19): text split, joined, trimmed, replaced, searched, cut or
/// changed in case.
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
        "slice" => str_slice(args)?,
        "sha256" => {
            let [text] = bind(args, ["text"])?;
            Value::Str(stdcore::hash::sha256_text(&string(text)?))
        }
        // An enum member is its name, or a `Member` of it and the values it carries (§14.19).
        "from_enum" => match bind(args, ["x"])? {
            [Some(Value::Str(name) | Value::Member { name, .. })] => Value::Str(name),
            _ => return None,
        },
        _ => return None,
    };
    Some(Ok(value))
}

/// A std call's `result[T, E]` (§5.4): `Ok` of the value it gave, or `Err` of its package's
/// error, of these fields, of why it failed.
pub(super) fn outcome(result: Result<Value, Entries>) -> Value {
    let (name, value) = match result {
        Ok(value) => (OK_MEMBER, value),
        Err(fields) => (ERR_MEMBER, Value::Error(fields)),
    };
    Value::Member {
        name: name.to_owned(),
        values: vec![value],
    }
}

/// A parse's result (§14.9): `Ok` of the value, or `Err` of an `int.Error`, a `float.Error`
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

    /// A call at load of `ns.name` with `args`, over an empty environment, a host named
    /// `afkd-test-host` and no zone.
    fn call(ns: Option<&str>, name: &str, args: Args<'_>) -> Given {
        call_in(None, ns, name, args)
    }

    /// [`call`] over `zone`.
    fn call_in(zone: Option<&dyn Zone>, ns: Option<&str>, name: &str, args: Args<'_>) -> Given {
        let host = LoadHost {
            env: &|_| None,
            hostname: &|| "afkd-test-host".to_owned(),
            zone,
        };
        call_at_load(ns, name, args, &host)
    }

    /// A zone that writes a second as `@<seconds>`, a layout as `<layout>@<seconds>`, reads
    /// whole seconds as text, and counts its weekday from a Thursday epoch, as UTC does.
    struct TestZone;

    impl Zone for TestZone {
        fn rfc3339(&self, seconds: i64) -> String {
            format!("@{seconds}")
        }

        fn format(&self, seconds: i64, layout: &str) -> String {
            format!("{layout}@{seconds}")
        }

        fn parse(&self, text: &str, layout: &str) -> Result<i64, String> {
            text.parse()
                .map_err(|_| format!("{text:?} does not match {layout:?}"))
        }

        fn weekday(&self, seconds: i64) -> u8 {
            u8::try_from((seconds.div_euclid(86_400) + 3).rem_euclid(7)).expect("a weekday")
        }
    }

    /// A call of `time.name` over [`TestZone`].
    fn time_call(name: &str, args: Args<'_>) -> Given {
        call_in(Some(&TestZone), Some("time"), name, args)
    }

    /// The time at second `unix` that [`TestZone`] wrote.
    fn at(unix: i64) -> Value {
        Value::Time {
            unix,
            text: Some(format!("@{unix}")),
        }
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
    fn ok_gives_the_ok_value_or_nil_on_an_err() {
        let member = |name: &str, value: Value| Value::Member {
            name: name.to_owned(),
            values: vec![value],
        };
        let ok = |r: Value| call(None, "ok", vec![(None, r)]);
        assert_eq!(
            ok(member(OK_MEMBER, text("夜間 ✓"))),
            Some(Ok(text("夜間 ✓")))
        );
        assert_eq!(ok(member(ERR_MEMBER, text("no"))), Some(Ok(Value::Nil)));
        assert_eq!(ok(text("not a result")), None);
        let named = call(
            None,
            "ok",
            vec![(Some("r"), member(OK_MEMBER, Value::Int(3)))],
        );
        assert_eq!(named, Some(Ok(Value::Int(3))));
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
            call(
                Some("list"),
                "contains",
                vec![(None, floats), (None, float(0.0))]
            ),
            Some(Ok(Value::Bool(true))),
            "-0.0 == 0.0, as the operator has it"
        );
        let words = Value::List(vec![text("blog")]);
        assert_eq!(
            call(
                Some("list"),
                "contains",
                vec![(None, words), (None, text("web"))]
            ),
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
            call(
                Some("map"),
                "has_key",
                vec![(None, map()), (None, text("blog"))]
            ),
            Some(Ok(Value::Bool(true))),
            "a key it holds"
        );
        assert_eq!(
            call(
                Some("map"),
                "has_key",
                vec![(None, map()), (None, text("web-ui"))]
            ),
            Some(Ok(Value::Bool(false))),
            "a key it lacks"
        );
    }

    #[test]
    fn str_slice_counts_characters_and_clamps() {
        let slice = |from: i64, to: Option<i64>| {
            let mut args = vec![(None, text("日本語テキスト")), (None, Value::Int(from))];
            args.extend(to.map(|to| (Some("to"), Value::Int(to))));
            call(Some("str"), "slice", args)
        };
        assert_eq!(slice(1, Some(3)), Some(Ok(text("本語"))), "by characters");
        assert_eq!(slice(4, None), Some(Ok(text("キスト"))), "to the end");
        assert_eq!(slice(5, Some(99)), Some(Ok(text("スト"))), "`to` clamped");
        assert_eq!(slice(99, None), Some(Ok(text(""))), "`from` clamped");
        let given = call(Some("str"), "slice", vec![(None, Value::List(Vec::new()))]);
        assert_eq!(given, None, "a list is `list.slice`'s");
    }

    #[test]
    fn map_delete_changes_a_variable_so_it_never_runs_at_load() {
        let map = Value::Map(Entries::first_wins(vec![("a".to_owned(), Value::Nil)]));
        let args = vec![(None, map), (None, text("a"))];
        assert_eq!(call(Some("map"), "delete", args), None);
    }

    #[test]
    fn arguments_bind_by_position_and_by_name() {
        let xs = Value::List((0..5).map(Value::Int).collect());
        assert_eq!(
            call(
                Some("list"),
                "slice",
                vec![
                    (None, xs),
                    (None, Value::Int(1)),
                    (Some("to"), Value::Int(3))
                ]
            ),
            Some(Ok(Value::List(vec![Value::Int(1), Value::Int(2)]))),
            "list.slice(xs, 1, to=3)"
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
        // The clock is read at run time only, with or without a zone.
        for name in ["now", "today"] {
            assert_eq!(call(Some("time"), name, Vec::new()), None, "time.{name}");
            assert_eq!(time_call(name, Vec::new()), None, "time.{name} in a zone");
        }
        assert_eq!(
            time_call("since", vec![(None, at(0))]),
            None,
            "time.since in a zone"
        );
        assert_eq!(call(Some("time"), "since", vec![(None, at(0))]), None);
        assert_eq!(
            time_call("sleep", vec![(None, Value::Duration(1))]),
            None,
            "time.sleep in a zone"
        );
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

    #[test]
    fn a_time_made_at_load_carries_the_zones_text_when_there_is_a_zone() {
        let seconds = |n| vec![(None, Value::Int(n))];
        assert_eq!(
            time_call("from_unix", seconds(0)),
            Some(Ok(at(0))),
            "text from the zone"
        );
        assert_eq!(
            call(Some("time"), "from_unix", seconds(-86_400)),
            Some(Ok(Value::Time {
                unix: -86_400,
                text: None
            })),
            "no zone, no text"
        );
        assert_eq!(
            time_call("from_unix", vec![(Some("seconds"), Value::Int(5))]),
            Some(Ok(at(5))),
            "by name"
        );
        assert_eq!(
            time_call("to_unix", vec![(None, at(-3))]),
            Some(Ok(Value::Int(-3)))
        );
        assert_eq!(
            call(Some("time"), "to_unix", vec![(None, at(-3))]),
            Some(Ok(Value::Int(-3))),
            "to_unix needs no zone"
        );
        assert_eq!(time_call("from_unix", vec![(None, text("0"))]), None);
        assert_eq!(time_call("to_unix", vec![(None, Value::Int(0))]), None);
    }

    #[test]
    fn a_second_out_of_range_fails_with_the_engines_reason() {
        let (first, last) = (*UNIX_SECONDS.start(), *UNIX_SECONDS.end());
        let range = format!("{first} to {last}");
        for n in [first, last] {
            assert_eq!(
                time_call("from_unix", vec![(None, Value::Int(n))]),
                Some(Ok(at(n)))
            );
        }
        for n in [first - 1, last + 1, i64::MIN, i64::MAX] {
            assert_eq!(
                time_call("from_unix", vec![(None, Value::Int(n))]),
                Some(Err(format!(
                    "time.from_unix's seconds must be {range}, not {n}"
                )))
            );
        }
        let add =
            |t: i64, ms: i64| time_call("add", vec![(None, at(t)), (None, Value::Duration(ms))]);
        assert_eq!(
            add(last, 1_000),
            Some(Err(format!(
                "time.add's result must be {range} seconds, not {}",
                last + 1
            )))
        );
        assert_eq!(
            add(first, -1),
            Some(Err(format!(
                "time.add's result must be {range} seconds, not {}",
                first - 1
            )))
        );
        // A duration past an i64's seconds is no overflow: the sum is made wide.
        assert_eq!(
            add(0, i64::MIN),
            Some(Err(format!(
                "time.add's result must be {range} seconds, not {}",
                i64::MIN.div_euclid(1000)
            )))
        );
        assert_eq!(add(last, 999), Some(Ok(at(last))), "rounded down");
    }

    #[test]
    fn add_rounds_down_and_binds_by_name() {
        let add = |args: Args<'_>| time_call("add", args);
        assert_eq!(
            add(vec![(None, at(10)), (None, Value::Duration(1_500))]),
            Some(Ok(at(11)))
        );
        assert_eq!(
            add(vec![(None, at(10)), (None, Value::Duration(-500))]),
            Some(Ok(at(9))),
            "-500ms is one second back"
        );
        assert_eq!(
            add(vec![(None, at(10)), (None, Value::Duration(-1_000))]),
            Some(Ok(at(9)))
        );
        assert_eq!(
            add(vec![
                (Some("d"), Value::Duration(2_000)),
                (Some("t"), at(0))
            ]),
            Some(Ok(at(2))),
            "by name, in either order"
        );
        assert_eq!(
            add(vec![(None, at(0)), (Some("x"), Value::Duration(1))]),
            None,
            "a parameter it does not have"
        );
        assert_eq!(add(vec![(None, at(0)), (None, Value::Int(1))]), None);
    }

    #[test]
    fn the_calendar_calls_give_nothing_without_a_zone() {
        let t = || (None, at(0));
        for (name, args) in [
            ("weekday", vec![t()]),
            ("format", vec![t(), (None, text("%F"))]),
            ("parse", vec![(None, text("0")), (None, text("%s"))]),
        ] {
            assert_eq!(call(Some("time"), name, args.clone()), None, "time.{name}");
            assert!(
                time_call(name, args).is_some(),
                "time.{name} has a value in a zone"
            );
        }
    }

    #[test]
    fn to_str_writes_a_time_as_interpolation_does() {
        let to_str = |t: Value| time_call("to_str", vec![(None, t)]);
        assert_eq!(to_str(at(5)), Some(Ok(text("@5"))), "the time's own text");
        assert_eq!(
            to_str(Value::Time {
                unix: -1,
                text: None
            }),
            Some(Ok(text("@-1"))),
            "the zone's text of a time with none"
        );
        assert_eq!(
            call(
                Some("time"),
                "to_str",
                vec![(
                    None,
                    Value::Time {
                        unix: 0,
                        text: None
                    }
                )]
            ),
            None,
            "no zone, no text"
        );
        assert_eq!(
            call(Some("time"), "to_str", vec![(Some("t"), at(7))]),
            Some(Ok(text("@7"))),
            "by name, from the text it holds"
        );
        assert_eq!(to_str(Value::Int(0)), None);
        assert_eq!(time_call("to_str", Vec::new()), None);
    }

    #[test]
    fn duration_to_str_writes_what_interpolation_writes() {
        let to_str = |d: Value| call(Some("duration"), "to_str", vec![(None, d)]);
        for ms in [0, 150, 59_600, -90_000, 138_120_000, i64::MIN, i64::MAX] {
            let d = Value::Duration(ms);
            assert_eq!(
                to_str(d.clone()),
                Some(Ok(Value::Str(d.interp_text().unwrap()))),
                "{ms}ms"
            );
        }
        assert_eq!(to_str(Value::Duration(0)), Some(Ok(text("0ms"))));
        assert_eq!(to_str(Value::Duration(-90_000)), Some(Ok(text("-1m30s"))));
        assert_eq!(to_str(Value::Duration(59_600)), Some(Ok(text("1m"))));
        assert_eq!(
            to_str(Value::Duration(138_120_000)),
            Some(Ok(text("1d14h")))
        );
        assert_eq!(
            call(
                Some("duration"),
                "to_str",
                vec![(Some("d"), Value::Duration(150))]
            ),
            Some(Ok(text("150ms"))),
            "by name"
        );
        assert_eq!(to_str(Value::Int(150)), None);
        assert_eq!(call(Some("duration"), "to_str", Vec::new()), None);
        assert_eq!(
            call(
                Some("duration"),
                "to_str",
                vec![(Some("x"), Value::Duration(1))]
            ),
            None,
            "a parameter it does not have"
        );
    }

    #[test]
    fn from_enum_gives_a_members_name_without_its_values() {
        let from_enum = |x: Value| call(Some("str"), "from_enum", vec![(None, x)]);
        assert_eq!(from_enum(text("Staging")), Some(Ok(text("Staging"))));
        let failed = Value::Member {
            name: "Failed".to_owned(),
            values: vec![text("red — 日本 ✓"), Value::Int(101)],
        };
        assert_eq!(from_enum(failed), Some(Ok(text("Failed"))));
        let queued = Value::Member {
            name: "Queued".to_owned(),
            values: Vec::new(),
        };
        assert_eq!(from_enum(queued), Some(Ok(text("Queued"))));
        assert_eq!(
            call(Some("str"), "from_enum", vec![(Some("x"), text("Fri"))]),
            Some(Ok(text("Fri"))),
            "by name"
        );
        assert_eq!(from_enum(Value::Int(3)), None);
        assert_eq!(from_enum(Value::Nil), None);
        assert_eq!(call(Some("str"), "from_enum", Vec::new()), None);
    }

    #[test]
    fn weekday_and_format_read_the_zone() {
        assert_eq!(
            time_call("weekday", vec![(None, at(0))]),
            Some(Ok(text("Thu")))
        );
        assert_eq!(
            time_call("weekday", vec![(None, at(-1))]),
            Some(Ok(text("Wed")))
        );
        assert_eq!(
            time_call(
                "format",
                vec![(None, at(5)), (Some("layout"), text("%F %Ö — 日本 ✓"))]
            ),
            Some(Ok(text("%F %Ö — 日本 ✓@5")))
        );
    }

    #[test]
    fn parse_reads_its_text_trimmed_and_quotes_it_as_given() {
        let parse = |input: &str, layout: &str| {
            time_call("parse", vec![(None, text(input)), (None, text(layout))])
        };
        assert_eq!(
            parse(" 1792888200\n", "%s"),
            Some(Ok(outcome(Ok(at(1_792_888_200)))))
        );
        let reason = "\"1.5\" does not match \"%s\"";
        // The zone is handed the trimmed text; the message quotes what the call was given.
        assert_eq!(
            parse(" 1.5 \n", "%s"),
            Some(Ok(outcome(Err(message(format!(
                "cannot read \" 1.5 \\n\" as \"%s\": {reason}"
            ))))))
        );
        assert_eq!(
            parse("31.02.2026 — 日本", "%d.%m.%Y"),
            Some(Ok(outcome(Err(message(
                "cannot read \"31.02.2026 — 日本\" as \"%d.%m.%Y\": \
                 \"31.02.2026 — 日本\" does not match \"%d.%m.%Y\""
                    .to_owned()
            )))))
        );
    }

    #[test]
    fn contains_and_unique_take_two_times_of_one_second_as_equal() {
        let plain = Value::Time {
            unix: 60,
            text: None,
        };
        assert_eq!(
            call(
                Some("list"),
                "contains",
                vec![(None, Value::List(vec![at(60)])), (None, plain.clone())]
            ),
            Some(Ok(Value::Bool(true)))
        );
        assert_eq!(
            call(
                Some("list"),
                "contains",
                vec![(None, Value::List(vec![at(60)])), (None, at(61))]
            ),
            Some(Ok(Value::Bool(false)))
        );
        assert_eq!(
            call(
                Some("list"),
                "unique",
                vec![(None, Value::List(vec![at(60), plain, at(61), at(60)]))]
            ),
            Some(Ok(Value::List(vec![at(60), at(61)]))),
            "the first of a second is kept"
        );
    }

    #[test]
    fn json_encode_writes_a_struct_in_the_lookups_order() {
        let fields = |identity: &str| {
            (identity == "Row").then(|| vec!["name".to_owned(), "level".to_owned()])
        };
        let row = Value::Struct {
            name: "Row".to_owned(),
            fields: [
                ("level".to_owned(), Value::Str("high".to_owned())),
                ("name".to_owned(), Value::Str("Kia".to_owned())),
            ]
            .into_iter()
            .collect(),
        };
        let given = |args: Args<'_>| json_encode_at_load(args, &fields);
        let text = |text: &str| Some(Ok(Value::Str(text.to_owned())));
        let flat = r#"{"name":"Kia","level":"high"}"#;
        assert_eq!(given(vec![(None, row.clone())]), text(flat));
        assert_eq!(given(vec![(Some("value"), row.clone())]), text(flat));
        assert_eq!(
            given(vec![
                (None, row.clone()),
                (Some("indent"), Value::Bool(false))
            ]),
            text(flat)
        );
        assert_eq!(
            given(vec![
                (None, row.clone()),
                (Some("indent"), Value::Bool(true))
            ]),
            text("{\n  \"name\": \"Kia\",\n  \"level\": \"high\"\n}")
        );
        assert_eq!(
            given(vec![(None, row.clone()), (Some("indent"), Value::Int(1))]),
            None,
            "a non-bool indent"
        );
        assert_eq!(
            given(vec![
                (None, row.clone()),
                (None, Value::Bool(true)),
                (None, Value::Nil)
            ]),
            None,
            "an argument past the parameters"
        );
        assert_eq!(given(vec![(Some("indent"), Value::Bool(true))]), None);
        assert_eq!(
            given(vec![(None, Value::Duration(1000))]),
            None,
            "a duration"
        );
    }

    #[test]
    fn json_decode_reads_text_as_ok_or_err() {
        use crate::reply::{ReplyStruct, Shape, ShapeField};
        let field = |name: &str, shape| ShapeField {
            name: name.to_owned(),
            shape,
            description: None,
        };
        let shape = ReplyShape {
            shown: "list[Row]".to_owned(),
            root: Shape::List(Box::new(Shape::Struct(0))),
            structs: vec![ReplyStruct {
                name: "Row".to_owned(),
                def: "Row".to_owned(),
                fields: vec![
                    field("name", Shape::String),
                    field("seats", Shape::Optional(Box::new(Shape::Int))),
                ],
                description: None,
            }],
            enums: Vec::new(),
        };
        let identities = ["Row".to_owned()];
        let given = |args: Args<'_>| json_decode_at_load(args, &shape, &identities);
        let text = |text: &str| (None, Value::Str(text.to_owned()));
        let row = Value::Struct {
            name: "Row".to_owned(),
            fields: [
                ("name".to_owned(), Value::Str("Kia — 日本".to_owned())),
                ("seats".to_owned(), Value::Nil),
            ]
            .into_iter()
            .collect(),
        };
        assert_eq!(
            given(vec![text(r#"[{"name": "Kia — 日本"}]"#)]),
            Some(Ok(outcome(Ok(Value::List(vec![row])))))
        );
        assert_eq!(
            given(vec![text(r#"[{"name": "Kia", "seats": 1.5}]"#)]),
            Some(Ok(outcome(Err(Entries::from([
                (
                    "message".to_owned(),
                    Value::Str("[0].seats is 1.5, not an int".to_owned())
                ),
                ("path".to_owned(), Value::Str("[0].seats".to_owned())),
            ])))))
        );
        assert_eq!(given(vec![(None, Value::Int(1))]), None, "a non-string");
        assert_eq!(
            given(vec![(Some("json"), Value::Str(String::new()))]),
            None,
            "a wrongly named argument"
        );
    }
}
