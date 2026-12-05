//! One datum, two paths: every std function that runs at load (§5.2) called through its
//! load-time twin, [`afkd_lang::consts::call_with_procs_at_load`], and through the
//! interpreter, on the same arguments, giving the same value or failing with the same reason.
//! The twin of a `list` function that takes a proc runs the harness's procs through
//! [`stand_in`], which gives what their bodies in [`PARITY_PROCS`] give, so the twin's walk of
//! its list is held to the run's.

use std::collections::BTreeSet;

use afkd_lang::consts::{
    call_with_procs_at_load, json_decode_at_load, json_encode_at_load, std_proc_identity, Composed,
    LoadHost, ProcRef, UNIX_SECONDS,
};
use afkd_lang::{
    std_at_load, Entries, Float, ReplyEnum, ReplyShape, ReplyStruct, Shape, ShapeField, ShapeMember,
};

use super::*;
use crate::wallclock::ClockZone;

/// An argument row: each argument with its name when it is named.
type Row = Vec<(Option<&'static str>, Value)>;

/// The procs the `list` and `fn` rows that call a proc call, declared beside the harness's service.
const PARITY_PROCS: &str = "is_big :: proc(n: int) -> bool { n > 2 }
word_len :: proc(s: str) -> int { len(s) }
";

/// What [`PARITY_PROCS`]'s procs give `args`, as a call at load runs them: `None` for any
/// other proc.
fn stand_in(proc: &Value, args: &[Value]) -> Option<Result<Value, String>> {
    let Value::Proc(ProcRef::Named(identity)) = proc else {
        return None;
    };
    match (identity.as_str(), args) {
        ("is_big", [Value::Int(n)]) => Some(Ok(Value::Bool(*n > 2))),
        ("word_len", [Value::Str(s)]) => {
            let len = i64::try_from(s.chars().count()).unwrap_or(i64::MAX);
            Some(Ok(Value::Int(len)))
        }
        _ => None,
    }
}

/// A proc of [`PARITY_PROCS`] as a value.
fn proc(name: &str) -> Value {
    Value::Proc(ProcRef::Named(name.to_owned()))
}

/// The std function `ns.name` as a value (§6.4): `int.to_str`.
fn std_value(ns: &str, name: &str) -> Value {
    Value::Proc(ProcRef::Named(std_proc_identity(ns, name)))
}

fn text(s: &str) -> Value {
    Value::Str(s.to_owned())
}

fn float(v: f64) -> Value {
    Value::Float(Float::new(v).unwrap())
}

/// A `time.Time` at second `unix`, with no text: the load's zone reads none into an argument.
fn time(unix: i64) -> Value {
    Value::Time { unix, text: None }
}

fn texts(items: &[&str]) -> Value {
    Value::List(items.iter().map(|item| text(item)).collect())
}

fn floats(items: &[f64]) -> Value {
    Value::List(items.iter().map(|&item| float(item)).collect())
}

fn ints(items: &[i64]) -> Value {
    Value::List(items.iter().map(|&item| Value::Int(item)).collect())
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

/// A result, the member `Ok(value)` or `Err(value)`.
fn member(name: &str, value: Value) -> Value {
    Value::Member {
        name: name.to_owned(),
        values: vec![value],
    }
}

/// One positional argument.
fn one(value: Value) -> Row {
    vec![(None, value)]
}

/// Positional arguments.
fn args<const N: usize>(values: [Value; N]) -> Row {
    values.into_iter().map(|value| (None, value)).collect()
}

/// The rows every function that runs at load is called with, by its qualified name: the edge
/// cases each core's own tests pin, with text that is not ASCII throughout.
fn cases() -> Vec<(&'static str, Row)> {
    let ledger = map(&[
        ("öre", Value::Int(1250)),
        ("kaffe — 日本", float(87.5)),
        ("note", Value::Nil),
    ]);
    vec![
        // The prelude (§14.2).
        ("len", one(texts(&["a", "日本"]))),
        ("len", one(ledger.clone())),
        ("len", one(text("日本 ✓\u{301}"))),
        // The functions of `list` and `map` (§14.24, §14.25), and `str.slice` (§14.19).
        ("map.has_key", args([ledger.clone(), text("kaffe — 日本")])),
        ("map.has_key", args([ledger.clone(), text("kaffe")])),
        ("list.contains", args([floats(&[-0.0]), float(0.0)])),
        (
            "list.contains",
            args([texts(&["blog", "web-ui"]), text("web")]),
        ),
        ("list.sort", one(texts(&["ö", "z", "a", "Z", "日本", ""]))),
        ("list.sort", one(floats(&[0.0, -0.0, -1.5, 2.0]))),
        ("list.sort", one(ints(&[3, i64::MIN, 3, -7]))),
        ("list.sort", one(Value::List(Vec::new()))),
        ("list.reverse", one(texts(&["a", "日本", "✓"]))),
        ("list.unique", one(floats(&[-0.0, 0.0, 1.5]))),
        ("list.unique", one(texts(&["日本", "a", "日本", ""]))),
        (
            "list.unique",
            one(Value::List(vec![Value::Nil, text("a"), Value::Nil])),
        ),
        ("ok", one(member("Ok", text("夜間 ✓")))),
        ("ok", one(member("Err", text("夜間 ✗")))),
        ("list.slice", args([ints(&[1, 2, 3, 4]), Value::Int(-3)])),
        (
            "str.slice",
            vec![
                (None, text("日本語テキスト")),
                (None, Value::Int(2)),
                (Some("to"), Value::Int(99)),
            ],
        ),
        (
            "str.slice",
            vec![
                (Some("to"), Value::Int(3)),
                (Some("from"), Value::Int(1)),
                (Some("s"), text("日本語テキスト")),
            ],
        ),
        (
            "list.slice",
            vec![
                (None, ints(&[1, 2, 3])),
                (None, Value::Int(2)),
                (Some("to"), Value::Int(1)),
            ],
        ),
        ("map.keys", one(ledger.clone())),
        ("map.values", one(ledger)),
        // The prelude (§14.2) again.
        ("int", one(float(-2.7))),
        ("int", one(float(1e300))),
        ("float", one(Value::Int(i64::MAX))),
        ("fail", one(text("日本 ✓"))),
        ("fail", Vec::new()),
        // The machine that loads (§14.6, §14.12).
        ("env.get", one(text("PATH"))),
        ("env.get", one(text("AFKD_PARITY_UNSET_日本"))),
        ("os.platform", Vec::new()),
        ("os.hostname", Vec::new()),
        // `time` (§14.8): the calculators, over the harness's zone, which writes a second as
        // `@<seconds>`. A time made at load carries that text, as a run's does.
        ("time.to_unix", one(time(-86_400))),
        ("time.from_unix", one(Value::Int(0))),
        ("time.from_unix", one(Value::Int(*UNIX_SECONDS.start()))),
        ("time.from_unix", one(Value::Int(*UNIX_SECONDS.end() + 1))),
        (
            "time.add",
            args([time(1_791_551_760), Value::Duration(-500)]),
        ),
        (
            "time.add",
            vec![
                (Some("d"), Value::Duration(1_500)),
                (Some("t"), time(1_791_551_760)),
            ],
        ),
        (
            "time.add",
            args([time(*UNIX_SECONDS.end()), Value::Duration(1_000)]),
        ),
        ("time.weekday", one(time(-1))),
        ("time.weekday", one(time(0))),
        (
            "time.format",
            args([time(1_791_551_760), text("%F %Ö — 日本 ✓")]),
        ),
        ("time.parse", args([text(" 1792888200\n"), text("%s")])),
        (
            "time.parse",
            args([text("31.02.2026 — 日本"), text("%d.%m.%Y")]),
        ),
        // The text of a time: the zone's reading of a time with none of its own.
        ("time.to_str", one(time(0))),
        ("time.to_str", one(time(-1))),
        ("time.to_str", one(time(1_791_551_765))),
        // `duration` (§14.27): the text of a duration, as the table of §14.27 has it.
        ("duration.to_str", one(Value::Duration(0))),
        ("duration.to_str", one(Value::Duration(150))),
        ("duration.to_str", one(Value::Duration(59_600))),
        ("duration.to_str", one(Value::Duration(-90_000))),
        ("duration.to_str", one(Value::Duration(138_120_000))),
        // The number and bool packages (§14.9).
        ("int.from_str", one(text(" 1_000\n"))),
        ("int.from_str", one(text("x — 日本"))),
        ("int.from_str", one(text("9223372036854775808"))),
        ("int.to_str", one(Value::Int(i64::MIN))),
        ("float.from_str", one(text("-2.5e-3"))),
        ("float.from_str", one(text("1e999"))),
        ("float.to_str", one(float(-0.0))),
        ("float.to_str", one(float(1e300))),
        ("bool.from_str", one(text("\ttrue\r\n"))),
        ("bool.from_str", one(text("True"))),
        ("bool.to_str", one(Value::Bool(false))),
        ("bool.parse_str", one(text(" OFF "))),
        ("bool.parse_str", one(text("ｙｅｓ"))),
        // `re` (§14.14).
        (
            "re.match",
            vec![
                (None, text("deploy: 日本\nstatus: ok")),
                (Some("pattern"), text(r"(?m)^status: \w+$")),
            ],
        ),
        (
            "re.match",
            vec![(None, text("x")), (Some("pattern"), text("(日本"))],
        ),
        (
            "re.find_all",
            vec![
                (None, text("PROJ-12 fixed, see proj-9 — 日本")),
                (Some("pattern"), text(r"(?i)proj-(\d+)")),
            ],
        ),
        (
            "re.find_all",
            vec![(None, text("baaac")), (Some("pattern"), text("a*"))],
        ),
        (
            "re.replace",
            vec![
                (None, text("café 1.2.3, メニュー 10.0.1")),
                (Some("pattern"), text(r"(\d+)\.(\d+)\.(\d+)")),
                (Some("replacement"), text("v$1.${2}x")),
            ],
        ),
        (
            "re.replace",
            vec![
                (None, text("x")),
                (Some("pattern"), text("(")),
                (Some("replacement"), text("y")),
            ],
        ),
        // `math` (§14.15).
        (
            "math.round",
            vec![(None, float(2.675)), (Some("places"), Value::Int(2))],
        ),
        ("math.round", one(float(-0.4))),
        (
            "math.round",
            vec![(None, float(2.5)), (Some("places"), Value::Int(-1))],
        ),
        ("math.floor", one(float(-0.5))),
        ("math.ceil", one(float(-0.5))),
        ("math.abs", one(Value::Int(i64::MIN))),
        ("math.abs", one(float(-0.0))),
        ("math.pow", args([float(10.0), float(400.0)])),
        ("math.pow", args([float(-8.0), float(0.5)])),
        ("math.pow", args([float(9.0), float(0.5)])),
        ("math.min", one(floats(&[0.0, -0.0, 1.5]))),
        ("math.min", one(Value::List(Vec::new()))),
        ("math.max", one(ints(&[3, -7, 12, 12]))),
        ("math.sum", one(Value::List(Vec::new()))),
        (
            "math.sum",
            vec![
                (None, Value::List(Vec::new())),
                (Some("zero"), Value::Int(0)),
            ],
        ),
        (
            "math.sum",
            vec![(None, Value::List(Vec::new())), (Some("zero"), float(0.0))],
        ),
        (
            "math.sum",
            vec![(None, floats(&[0.1, 0.2])), (Some("zero"), float(0.0))],
        ),
        (
            "math.sum",
            vec![
                (None, ints(&[i64::MAX, 1, -2])),
                (Some("zero"), Value::Int(0)),
            ],
        ),
        // `csv` (§14.16).
        (
            "csv.decode",
            vec![
                (None, text("\u{feff}vara;öre\r\nkaffe — 日本;1250\r\n")),
                (Some("sep"), text(";")),
            ],
        ),
        ("csv.decode", one(text("\"日本\n✓\",b\nö,\"日本\"x\n"))),
        (
            "csv.decode_rows",
            one(text("a,\"b, c\"\n\"say \"\"hej\"\"\",d\n")),
        ),
        (
            "csv.decode_rows",
            vec![(None, text("a")), (Some("sep"), text(";;"))],
        ),
        (
            "csv.encode",
            one(Value::List(vec![
                texts(&["\u{feff}id", "a,b"]),
                texts(&["two\nlines", "日本 ✓"]),
            ])),
        ),
        // `path` (§14.18).
        (
            "path.join",
            one(texts(&["/srv/", "/logs — 日本", "", "ü.md"])),
        ),
        ("path.base", one(text("/srv/logs — 日本/rapport — ü.md"))),
        ("path.base", one(text("//"))),
        ("path.dir", one(text("/"))),
        ("path.dir", one(text("rapport.md"))),
        ("path.ext", one(text(".bashrc"))),
        ("path.ext", one(text("日本/ノート.テキスト"))),
        // `str` (§14.19).
        ("str.split", args([text("日本ü"), text("")])),
        ("str.split", args([text("a — b — c"), text(" — ")])),
        ("str.join", args([texts(&["a", "日本", ""]), text(" — ")])),
        ("str.lines", one(text("a\r\nb\n\nc\rd\n"))),
        ("str.trim", one(text("\u{3000} rapport ✓\t\n"))),
        (
            "str.trim_start",
            one(text("\u{3000}\t rapport ✓\u{a0}\r\n")),
        ),
        ("str.trim_start", one(text("\u{200b} ü "))),
        ("str.trim_end", one(text("\u{a0} rapport ✓\t\r\n"))),
        ("str.trim_end", one(text(" ü\u{200b}"))),
        (
            "str.replace",
            args([text("aaa — 日本"), text("aa"), text("b")]),
        ),
        ("str.contains", args([text("rapport — 日本"), text("日本")])),
        ("str.starts_with", args([text("日本語"), text("日本")])),
        ("str.ends_with", args([text("rapport.md"), text(".MD")])),
        ("str.lower", one(text("ÅSA İ ΣΑΣ"))),
        ("str.upper", one(text("straße ﬁ"))),
        ("str.sha256", one(text(""))),
        ("str.sha256", one(text("日本 ✓"))),
        // An enum member that carries nothing is its name; one that carries values gives its
        // name alone.
        ("str.from_enum", one(text("Staging"))),
        (
            "str.from_enum",
            one(Value::Member {
                name: "Failed".to_owned(),
                values: vec![text("red — 日本 ✓"), Value::Int(101)],
            }),
        ),
        // `fn` (§14.21), over the harness's procs and std values.
        (
            "fn.compose",
            args([std_value("int", "to_str"), proc("word_len")]),
        ),
        (
            "fn.partial",
            vec![
                (None, Value::Proc(ProcRef::Named("notify".to_owned()))),
                (Some("via"), text("pager — 日本")),
                (Some("count"), Value::Int(2)),
            ],
        ),
        // `list` (§14.24): the functions that call a proc on each item, over the harness's
        // procs and std values.
        (
            "list.map",
            args([ints(&[3, -1]), std_value("int", "to_str")]),
        ),
        ("list.map", args([ints(&[]), proc("is_big")])),
        ("list.filter", args([ints(&[1, 3, 5, 2]), proc("is_big")])),
        ("list.any", args([ints(&[3, 1]), proc("is_big")])),
        ("list.any", args([ints(&[]), proc("is_big")])),
        ("list.all", args([ints(&[3, 1, 4]), proc("is_big")])),
        ("list.all", args([ints(&[]), proc("is_big")])),
        ("list.find", args([ints(&[1, 4, 9]), proc("is_big")])),
        ("list.find", args([ints(&[1, 2]), proc("is_big")])),
        (
            "list.sort_by",
            args([texts(&["ccc", "日本", "a", "bb"]), proc("word_len")]),
        ),
        (
            "list.sort_by",
            vec![
                (Some("key"), std_value("bool", "to_str")),
                (
                    Some("xs"),
                    Value::List(vec![Value::Bool(true), Value::Bool(false)]),
                ),
            ],
        ),
        (
            "list.map",
            args([
                ints(&[10, 7]),
                Value::Composed(Box::new(Composed {
                    first: std_value("int", "to_str"),
                    then: proc("word_len"),
                })),
            ]),
        ),
        // `concat` joins two lists and leaves both as they were.
        (
            "list.concat",
            args([texts(&["日本 ✓", "a"]), texts(&["", "日本"])]),
        ),
        ("list.concat", args([texts(&[]), texts(&["日本 ✓"])])),
        ("list.concat", args([texts(&["日本 ✓"]), texts(&[])])),
        // `result` (§14.26): `is_ok` and `is_err` say which member a result is.
        ("result.is_ok", one(member("Ok", Value::Int(42)))),
        (
            "result.is_ok",
            one(member("Err", text("not a number — 日本"))),
        ),
        ("result.is_err", one(member("Ok", Value::Int(42)))),
        (
            "result.is_err",
            one(member("Err", text("not a number — 日本"))),
        ),
    ]
}

/// `Level :: enum { Low, High }`, whose members carry nothing.
fn level_shape() -> Shape {
    Shape::Enum {
        members: vec!["Low".to_owned(), "High".to_owned()],
        description: None,
    }
}

/// The shape of a type written `shown` whose value is `root`, over `Row :: struct { name:
/// str, level: Level, seats: int? }` as struct 0 and `Build :: enum { Queued, Running(int),
/// Failed(str, int) }` as enum 0.
fn row_shaped(shown: &str, root: Shape) -> ReplyShape {
    let field = |name: &str, shape: Shape| ShapeField {
        name: name.to_owned(),
        shape,
        description: None,
    };
    let member = |name: &str, values: Vec<Shape>| ShapeMember {
        name: name.to_owned(),
        values,
        description: None,
    };
    ReplyShape {
        shown: shown.to_owned(),
        root,
        structs: vec![ReplyStruct {
            name: "Row".to_owned(),
            def: "Row".to_owned(),
            fields: vec![
                field("name", Shape::String),
                field("level", level_shape()),
                field("seats", Shape::Optional(Box::new(Shape::Int))),
            ],
            description: None,
        }],
        enums: vec![ReplyEnum {
            name: "Build".to_owned(),
            def: "Build".to_owned(),
            members: vec![
                member("Queued", vec![]),
                member("Running", vec![Shape::Int]),
                member("Failed", vec![Shape::String, Shape::Int]),
            ],
            description: None,
        }],
    }
}

/// `json.encode`'s rows, each a value with the shape of its type and the `indent` it is
/// passed, `None` when left out: the §14.10 table, over `Row :: struct { name: str, level:
/// Level, seats: int? }`, whose declaration order is not byte-wise, and `Build :: enum {
/// Queued, Running(int), Failed(str, int) }`. Kept apart from [`cases`]: the twin takes a
/// lookup of the struct's fields, and the engine a shape.
fn json_cases() -> Vec<(&'static str, Value, ReplyShape, Option<bool>)> {
    let level = level_shape();
    let shaped = row_shaped;
    let row = Value::Struct {
        name: "Row".to_owned(),
        fields: Entries::from([
            ("level".to_owned(), text("High")),
            ("name".to_owned(), text("Kia — 日本")),
            ("seats".to_owned(), Value::Nil),
        ]),
    };
    let build = |name: &str, values: Vec<Value>| Value::Member {
        name: name.to_owned(),
        values,
    };
    let row_shape = || shaped("Row", Shape::Struct(0));
    let rows = || shaped("list[Row]", Shape::List(Box::new(Shape::Struct(0))));
    vec![
        ("row", row.clone(), row_shape(), None),
        (
            "row.seats",
            Value::Nil,
            shaped("int?", Shape::Optional(Box::new(Shape::Int))),
            None,
        ),
        (
            "Build.Failed",
            build("Failed", vec![text("red"), Value::Int(101)]),
            shaped("Build", Shape::Tagged(0)),
            None,
        ),
        (
            "Build.Running",
            build("Running", vec![Value::Int(2)]),
            shaped("Build", Shape::Tagged(0)),
            None,
        ),
        (
            "Level.Low",
            text("Low"),
            shaped("Level", level.clone()),
            None,
        ),
        (
            "keys",
            map(&[
                ("b", Value::Int(1)),
                ("B", Value::Int(2)),
                ("日本", Value::Int(3)),
            ]),
            shaped(
                "map[str, int]",
                Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)),
            ),
            None,
        ),
        (
            "ints",
            ints(&[690, -1]),
            shaped("list[int]", Shape::List(Box::new(Shape::Int))),
            None,
        ),
        ("690.0", float(690.0), shaped("float", Shape::Float), None),
        (
            "0.1 + 0.2",
            float(0.1 + 0.2),
            shaped("float", Shape::Float),
            None,
        ),
        (
            "escaped",
            text("say \"hi\"\ttab / ✓"),
            shaped("str", Shape::String),
            None,
        ),
        (
            "[ row ] indent=true",
            Value::List(vec![row.clone()]),
            rows(),
            Some(true),
        ),
        ("row indent=false", row, row_shape(), Some(false)),
    ]
}

/// `json.encode`, whose twin reads a struct's fields off a lookup, writes what the engine's
/// encoder writes for each of [`json_cases`].
#[test]
fn json_encode_twin_writes_what_the_engine_writes() {
    let h = Harness::new("$ echo ready", PARITY_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    for (key, value, shape, indent) in json_cases() {
        let mut passed = vec![(None, value.clone())];
        passed.extend(indent.map(|indent| (Some("indent"), Value::Bool(indent))));
        let fields = |identity: &str| {
            shape
                .structs
                .iter()
                .find(|declared| declared.name == identity)
                .map(|declared| declared.fields.iter().map(|f| f.name.clone()).collect())
        };
        let twin = json_encode_at_load(passed, &fields)
            .unwrap_or_else(|| panic!("{key}: the twin gave nothing"));
        let expr = ir::Expr::JsonEncode {
            value: Box::new(ir::Expr::Value(value)),
            indent: indent.map(|indent| Box::new(ir::Expr::Value(Value::Bool(indent)))),
            shape: Box::new(shape.clone()),
        };
        let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
        let engine = evaluator.eval(&mut frame, &expr, &ctx);
        match (twin, engine) {
            (Ok(twin), Ok(engine)) => assert_eq!(
                format!("{:?}", Val::from_value(&twin)),
                format!("{engine:?}"),
                "{key}"
            ),
            (twin, engine) => panic!("{key}: the twin gave {twin:?}, the engine {engine:?}"),
        }
    }
}

/// `json.decode`'s rows, each a key, a text, the shape of the type it is read as and the
/// identity of each of that shape's structs: the §14.10 table, over [`row_shaped`]'s `Row`
/// and `Build`.
fn json_decode_cases() -> Vec<(&'static str, &'static str, ReplyShape, Vec<String>)> {
    let row = || vec!["Row".to_owned()];
    let levels = Shape::Map(Box::new(level_shape()), Box::new(Shape::Int));
    vec![
        (
            "list[Row]",
            r#"[{"name": "Kia — 日本", "level": "High"}]"#,
            row_shaped("list[Row]", Shape::List(Box::new(Shape::Struct(0)))),
            row(),
        ),
        (
            "Row?",
            "null",
            row_shaped("Row?", Shape::Optional(Box::new(Shape::Struct(0)))),
            row(),
        ),
        (
            "Build.Failed",
            r#"{"Failed": {"0": "red", "1": 101}}"#,
            row_shaped("Build", Shape::Tagged(0)),
            row(),
        ),
        (
            "map[Level, int]",
            r#"{"Low": 1, "High": 2}"#,
            row_shaped("map[Level, int]", levels.clone()),
            row(),
        ),
        (
            "map[Level, int] huge",
            r#"{"huge": 1}"#,
            row_shaped("map[Level, int]", levels),
            row(),
        ),
        (
            "[0].seats",
            r#"[{"name": "Kia", "level": "Low", "seats": 1.5}]"#,
            row_shaped("list[Row]", Shape::List(Box::new(Shape::Struct(0)))),
            row(),
        ),
        (
            "invalid",
            "[1, 2",
            row_shaped("list[int]", Shape::List(Box::new(Shape::Int))),
            row(),
        ),
        (
            "invalid second line",
            "[1,\n 2,\n x]",
            row_shaped("list[int]", Shape::List(Box::new(Shape::Int))),
            row(),
        ),
    ]
}

/// `json.decode`, whose twin builds structs by identity, reads each of [`json_decode_cases`]
/// as the engine reads it: the same `Ok` value, or the same `Err` with its `message` and
/// `path`.
#[test]
fn json_decode_twin_reads_what_the_engine_reads() {
    let h = Harness::new("$ echo ready", PARITY_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let mut errors = 0;
    for (key, body, shape, identities) in json_decode_cases() {
        let twin = json_decode_at_load(vec![(None, text(body))], &shape, &identities)
            .unwrap_or_else(|| panic!("{key}: the twin gave nothing"));
        let expr = ir::Expr::JsonDecode {
            text: Box::new(ir::Expr::Value(text(body))),
            shape: Box::new(shape.clone()),
        };
        let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
        let engine = evaluator.eval(&mut frame, &expr, &ctx);
        match (twin, engine) {
            (Ok(twin), Ok(engine)) => {
                let (twin, engine) = (Val::from_value(&twin), format!("{engine:?}"));
                errors += usize::from(matches!(twin, Val::Err(_)));
                assert_eq!(format!("{twin:?}"), engine, "{key}");
            }
            (twin, engine) => panic!("{key}: the twin gave {twin:?}, the engine {engine:?}"),
        }
    }
    assert_eq!(errors, 4, "the rows that fall short of their type");
}

/// The qualified name of std function `name` of `ns`, `None` for the prelude.
fn qualified(ns: Option<&str>, name: &str) -> String {
    ns.map_or_else(|| name.to_owned(), |ns| format!("{ns}.{name}"))
}

#[test]
fn every_function_that_runs_at_load_has_a_case() {
    let marked: BTreeSet<String> = std_at_load()
        .into_iter()
        .map(|(ns, name)| qualified(ns, name))
        .collect();
    let mut cased: BTreeSet<String> = cases()
        .into_iter()
        .map(|(name, _)| name.to_owned())
        .collect();
    if !json_cases().is_empty() {
        cased.insert("json.encode".to_owned());
    }
    if !json_decode_cases().is_empty() {
        cased.insert("json.decode".to_owned());
    }
    assert_eq!(
        marked.difference(&cased).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "marked to run at load, with no case"
    );
    assert_eq!(
        cased.difference(&marked).collect::<Vec<_>>(),
        Vec::<&String>::new(),
        "a case of a function not marked to run at load"
    );
}

#[test]
fn each_twin_gives_what_the_engine_gives() {
    let h = Harness::new("$ echo ready", PARITY_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let host = LoadHost {
        env: &|name| std::env::var(name).ok(),
        hostname: &|| "afkd-test-host".to_owned(),
        zone: Some(&ClockZone(&h.unix)),
    };
    let marked = std_at_load();
    for (key, row) in cases() {
        let &(ns, name) = marked
            .iter()
            .find(|&&(ns, name)| qualified(ns, name) == key)
            .unwrap_or_else(|| panic!("{key} is not marked to run at load"));
        let shown = format!("{key}{row:?}");
        let value = |value: &Value| ir::Expr::Value(value.clone());
        let expr = match (ns, name) {
            (Some("env"), "get") => ir::Expr::EnvGet(Box::new(value(&row[0].1))),
            (None, "fail") => ir::Expr::Fail(row.first().map(|(_, v)| Box::new(value(v)))),
            _ => ir::Expr::Call {
                callee: Callee::Std { ns, name },
                args: row
                    .iter()
                    .map(|(name, v)| ir::Arg {
                        name: name.map(str::to_owned),
                        mutable: false,
                        value: value(v),
                    })
                    .collect(),
            },
        };
        let twin = call_with_procs_at_load(ns, name, row, &host, &mut |proc, args| {
            stand_in(proc, &args)
        })
        .unwrap_or_else(|| panic!("{shown}: the twin gave nothing"));
        let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
        let engine = evaluator.eval(&mut frame, &expr, &ctx);
        match (twin, engine) {
            // Debug tells `-0.0` from `0.0`, which `==` does not.
            (Ok(twin), Ok(engine)) => assert_eq!(
                format!("{:?}", Val::from_value(&twin)),
                format!("{engine:?}"),
                "{shown}"
            ),
            (Err(twin), Err(engine)) => {
                assert_eq!(format!("daemon.afk:3: {twin}"), engine.reason, "{shown}");
            }
            (twin, engine) => panic!("{shown}: the twin gave {twin:?}, the engine {engine:?}"),
        }
    }
}

#[test]
fn a_std_error_at_load_lowers_to_the_runs_error() {
    // `csv.decode_rows`'s `Err` at load, lowered, is the `csv.Error` a run builds, its
    // `line` and `column` ints.
    let fields = Entries::from([
        (
            "message".to_owned(),
            text("line 2, column 3: a quoted field is not closed"),
        ),
        ("line".to_owned(), Value::Int(2)),
        ("column".to_owned(), Value::Int(3)),
    ]);
    let Val::Error(error) = Val::from_value(&Value::Error(fields)) else {
        panic!("a std error lowers to an error");
    };
    assert_eq!(
        error.fields.get("line").cloned(),
        Some(Val::Int(2)),
        "an int field"
    );
    assert_eq!(error.fields.len(), 3, "every field");
}
