//! A proc as an agent's tool (reference §7.6): what the agent is handed for each proc in its
//! `~tools`, the tool's name, its description and the JSON schema of what it takes, and the
//! shape its answer is written in. The checker builds it at load from the proc's declaration
//! and its `///` lines. Vendor-blind: a provider hands it to its CLI however the CLI takes
//! tools.

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::consts::Value;
use crate::reply::ReplyShape;

/// The parameter of an agent of a declared kind, and of a call to one, that takes the
/// procs it calls as tools (reference §7.6).
pub(crate) const TOOLS: &str = "tools";

/// The tool a proc is (reference §7.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDef {
    /// Its name: the proc's, as declared, `run_check`.
    pub name: String,
    /// What it does: the proc's summary, then a blank line and its `Returns` paragraph as
    /// written when it returns a value.
    pub description: String,
    /// What it takes: a struct of the proc's parameters an `fn.partial` does not set, in order,
    /// each described by its item of the `Parameters:` block, wrapped lines joined.
    pub input: ReplyShape,
    /// Whether the agent must give each field of [`input`](Self::input)'s struct, in
    /// order: a positional parameter always, a named-only one when it has no default.
    pub required: Vec<bool>,
    /// The shape its value is written in, as `json.encode` writes it; `None` for a proc
    /// that returns nothing.
    pub returns: Option<ReplyShape>,
}

impl ToolDef {
    /// The JSON schema of the tool's input: an object of the parameters it takes, those
    /// [`required`](Self::required) marks listed as required, and no other property.
    #[must_use]
    pub fn input_schema(&self) -> Json {
        self.input
            .input_schema(&self.required)
            .unwrap_or_else(|| serde_json::json!({"type": "object"}))
    }
}

/// What a proc's own declaration holds for the proc as an agent's tool (reference §7.6): the
/// tool it is when an `fn.partial` sets the parameters `bound` names, or the text the load
/// gives for why it is none. A proc value carries its declaration, so the run finds this
/// `ProcTool` by the value's proc and the parameters it has bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcTool {
    /// The names of the parameters the value has set, sorted; none for the whole proc.
    pub bound: Vec<String>,
    /// The tool, or the load's messages for the proc, in the load's order, joined by `; `.
    pub tool: Result<ToolDef, String>,
}

impl ProcTool {
    /// The card of `tools` for the parameters `bound` names, in any order.
    #[must_use]
    pub fn find<'a>(tools: &'a [Self], bound: &[String]) -> Option<&'a Self> {
        let mut sorted: Vec<&str> = bound.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        tools.iter().find(|card| {
            card.bound
                .iter()
                .map(String::as_str)
                .eq(sorted.iter().copied())
        })
    }
}

/// The error for a std function `shown` in `tools`: its own declaration holds no tool.
#[must_use]
pub fn std_function_fault(shown: &str) -> String {
    format!("tools takes procs, and {shown} is a std function")
}

/// The error for `shown` in `tools`, a proc value of type `ty` whose chain ends at a composed
/// proc, which no one declaration gives.
#[must_use]
pub fn by_name_fault(shown: &str, ty: &str) -> String {
    format!("tools takes procs by name, and {shown} is a {ty} value")
}

/// The error for two tools of one `name` in `tools`.
#[must_use]
pub fn two_tools_fault(name: &str) -> String {
    format!("tools holds two tools named {name}")
}

/// A tool of an agent declared with `::`: what it is, and the proc it calls, known at load,
/// a [`Value::Proc`] or the [`Value::Bound`] an `fn.partial` gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    /// The tool.
    pub def: ToolDef,
    /// The proc it calls.
    pub proc: Value,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::consts::{BoundProc, ProcRef};
    use crate::Value;

    /// The tools of agent `name` in the config `src` loads.
    fn tools(src: &str, name: &str) -> Vec<super::Tool> {
        let config = crate::testload::config(&[("daemon.afk", src)]);
        let agent = config.agents.iter().find(|a| a.name == name);
        agent.expect("the agent").tools.clone()
    }

    #[test]
    fn a_card_is_found_by_the_parameters_bound_in_any_order() {
        let card = |bound: &[&str], text: &str| super::ProcTool {
            bound: bound.iter().map(|name| (*name).to_owned()).collect(),
            tool: Err(text.to_owned()),
        };
        let cards = [
            card(&[], "whole"),
            card(&["by"], "by"),
            card(&["by", "n"], "by and n"),
        ];
        let find = |bound: &[&str]| {
            let bound: Vec<String> = bound.iter().map(|name| (*name).to_owned()).collect();
            super::ProcTool::find(&cards, &bound).map(|card| card.tool.clone())
        };
        assert_eq!(find(&[]), Some(Err("whole".into())));
        assert_eq!(find(&["by"]), Some(Err("by".into())));
        assert_eq!(find(&["n", "by"]), Some(Err("by and n".into())), "unsorted");
        assert_eq!(find(&["other"]), None);
    }

    #[test]
    fn a_tools_schema_is_its_parameters_each_described_as_a_field() {
        // Every JSON type a parameter takes, a defaulted positional one required as every
        // positional one is, a named-only one required without a default and optional with
        // one; each item's text on its property, a wrapped line joined to it by a space and
        // `name: text` read as `name : text` is, joined with a described enum's or struct's
        // own as a struct field's is, and unicode kept; the description is the summary, a
        // blank line and the `Returns` paragraph.
        let src = r#"import "ai:claude"

/// How sure a finding is.
Level :: enum { Low, High }

/// Where a build stands.
Build :: enum {
  Queued,
  /// Running, with the jobs left.
  Running(int),
}

/// A directory — ディレクトリ.
Tree :: struct { name: str, kids: list[Tree] }

/// Files a finding about the code.
/// It is kept until the next run.
///
/// Parameters:
///   path     : Where, from the repo root — 日本.
///   level: How sure.
///   build    : The build
///              it was seen in.
///   tree     : The directory.
///   scores   : Scores by file, per run.
///   note     : A note, if any.
///   line     : Which line.
///   reviewer : Who looks next.
///   urgent   : Whether it jumps the queue ✓.
///
/// Returns the finding's id.
file_finding :: proc(
  path: str,
  level: Level,
  build: Build,
  tree: Tree,
  scores: list[map[str, float]],
  note: str?,
  line := 1,
  ~reviewer: str,
  ~urgent := false,
) -> str {
  path
}

finder :: agent(claude) { tools file_finding }
"#;
        let tools = tools(src, "finder");
        let [tool] = tools.as_slice() else {
            panic!("one tool: {tools:?}");
        };
        assert_eq!(
            tool.def.name, "file_finding",
            "a tool is named for its proc"
        );
        assert_eq!(
            tool.def.description,
            "Files a finding about the code.\nIt is kept until the next run.\n\n\
             Returns the finding's id.",
            "the description is the summary, a blank line and the Returns paragraph"
        );
        assert_eq!(
            tool.proc,
            Value::Proc(ProcRef::Named("file_finding".into())),
            "the proc it calls"
        );
        let want = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Where, from the repo root — 日本."},
                "line": {"type": "integer", "description": "Which line."},
                "level": {
                    "type": "string",
                    "enum": ["Low", "High"],
                    "description": "How sure.\n\nHow sure a finding is.",
                },
                "build": {"$ref": "#/$defs/Build", "description": "The build it was seen in."},
                "tree": {"$ref": "#/$defs/Tree", "description": "The directory."},
                "scores": {
                    "type": "array",
                    "items": {"type": "object", "additionalProperties": {"type": "number"}},
                    "description": "Scores by file, per run.",
                },
                "note": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "description": "A note, if any.",
                },
                "reviewer": {"type": "string", "description": "Who looks next."},
                "urgent": {"type": "boolean", "description": "Whether it jumps the queue ✓."},
            },
            "required": ["path", "level", "build", "tree", "scores", "note", "line", "reviewer"],
            "additionalProperties": false,
            "$defs": {
                "Tree": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "kids": {"type": "array", "items": {"$ref": "#/$defs/Tree"}},
                    },
                    "required": ["name", "kids"],
                    "additionalProperties": false,
                    "description": "A directory — ディレクトリ.",
                },
                "Build": {
                    "anyOf": [
                        {"type": "string", "enum": ["Queued"]},
                        {
                            "type": "object",
                            "properties": {"Running": {"type": "integer"}},
                            "required": ["Running"],
                            "additionalProperties": false,
                            "description": "Running, with the jobs left.",
                        },
                    ],
                    "description": "Where a build stands.",
                },
            },
        });
        assert_eq!(tool.def.input_schema(), want, "the input schema");
        let returns = tool.def.returns.as_ref().map(|shape| shape.shown.as_str());
        assert_eq!(returns, Some("str"), "the shape its value is written in");
    }

    #[test]
    fn a_std_enum_parameter_carries_its_packages_description() {
        let src = r#"import "ai:claude"
import "std:time"

/// Books a day.
///
/// Parameters:
///   day : Which day.
///
/// Returns what was booked.
book :: proc(day: time.Weekday) -> str {
  "booked"
}

finder :: agent(claude) { tools book }
"#;
        let tools = tools(src, "finder");
        let [tool] = tools.as_slice() else {
            panic!("one tool: {tools:?}");
        };
        let doc = crate::collection::package("std:time", crate::agent::fixture())
            .expect("std:time")
            .type_docs()
            .into_iter()
            .find(|doc| doc.name == "Weekday")
            .expect("time.Weekday");
        let lines: Vec<String> = doc
            .values
            .iter()
            .map(|value| format!("{}: {}", value.name, value.description))
            .collect();
        let std_text = format!("{}\n\n{}", doc.description, lines.join("\n"));
        let schema = tool.def.input_schema();
        assert_eq!(
            schema["properties"]["day"],
            json!({
                "type": "string",
                "enum": ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"],
                "description": format!("Which day.\n\n{std_text}"),
            }),
            "the parameter's text, then the type's"
        );
    }

    #[test]
    fn a_bound_parameter_is_no_part_of_the_tool() {
        // A constant agent's tool of an `fn.partial`: the parameter it sets is left out of the
        // input, and the value it is bound to rides with the proc; a proc that returns
        // nothing has no `Returns` paragraph and no shape to write a value in.
        let src = r#"import "ai:codex"
import "std:fn"

GREETING :: "hello — こんにちは"

/// Says a line to the log.
///
/// Parameters:
///   text : What to say.
///   loud : Whether to shout it.
say :: proc(text: str, loud: bool) { }

greeter :: agent(codex) { tools fn.partial(say, text=GREETING) }
"#;
        let tools = tools(src, "greeter");
        let [tool] = tools.as_slice() else {
            panic!("one tool: {tools:?}");
        };
        assert_eq!(tool.def.description, "Says a line to the log.");
        assert_eq!(tool.def.returns, None, "it returns nothing");
        assert_eq!(
            tool.def.input_schema(),
            json!({
                "type": "object",
                "properties": {
                    "loud": {"type": "boolean", "description": "Whether to shout it."},
                },
                "required": ["loud"],
                "additionalProperties": false,
            })
        );
        let Value::Bound(bound) = &tool.proc else {
            panic!("a bound proc: {:?}", tool.proc);
        };
        let BoundProc { proc, values } = &**bound;
        assert_eq!(*proc, ProcRef::Named("say".into()));
        assert_eq!(
            values.get("text"),
            Some(&Value::Str("hello — こんにちは".into()))
        );
    }

    #[test]
    fn a_list_given_as_a_value_is_the_tools_written_in_place() {
        // A constant list in a block, a constant's field holding an `fn.partial`, and a
        // constant list in a local agent's block: each gives the agent the
        // tools the same procs written in place give, the name, the description, the input
        // without the parameter bound, and the values bound alike.
        let src = r#"import "ai:codex"
import "std:fn"

GREETING :: "hello — こんにちは"

/// Says a line to the log.
///
/// Parameters:
///   text : What to say.
///   loud : Whether to shout it.
say :: proc(text: str, loud: bool) { }

/// Warns about a line — 警告.
///
/// Parameters:
///   text : What to warn of.
///   loud : Whether to shout it.
warn :: proc(text: str, loud: bool) { }

Job :: struct { name: str, step: proc(loud: bool) }

KIT :: [ fn.partial(warn, text=GREETING), fn.partial(say, text=GREETING) ]
NIGHTLY :: Job{ name: "nightly — 夜", step: fn.partial(say, text=GREETING) }

in_place :: agent(codex) { tools fn.partial(warn, text=GREETING), fn.partial(say, text=GREETING) }
one_in_place :: agent(codex) { tools fn.partial(say, text=GREETING) }
listed :: agent(codex) { tools KIT }
stepped :: agent(codex) { tools NIGHTLY.step }

go :: proc() {
  local :: agent(codex) { tools KIT }
  _ = ask local("Go.")
}
"#;
        let written = tools(src, "in_place");
        let [warner, sayer] = written.as_slice() else {
            panic!("two tools: {written:?}");
        };
        assert_eq!(warner.def.name, "warn");
        assert_eq!(warner.def.description, "Warns about a line — 警告.");
        assert_eq!(sayer.def.name, "say");
        assert_eq!(
            sayer.def.input_schema(),
            json!({
                "type": "object",
                "properties": {
                    "loud": {"type": "boolean", "description": "Whether to shout it."},
                },
                "required": ["loud"],
                "additionalProperties": false,
            }),
            "the bound parameter is no part of the input"
        );
        let Value::Bound(bound) = &sayer.proc else {
            panic!("a bound proc: {:?}", sayer.proc);
        };
        assert_eq!(
            bound.values.get("text"),
            Some(&Value::Str("hello — こんにちは".into()))
        );
        assert_eq!(
            tools(src, "listed"),
            written,
            "a constant list in a block gives the tools its items give in a list in the block"
        );
        assert_eq!(
            tools(src, "stepped"),
            tools(src, "one_in_place"),
            "a constant's field holding an fn.partial is the tool the fn.partial gives alone"
        );
        assert_eq!(
            tools(src, "go::local"),
            written,
            "a constant list in a local agent's block"
        );
    }

    #[test]
    fn a_name_that_holds_a_partial_is_the_tool_written_in_place() {
        // A constant holding an `fn.partial`, another package's, and a constant holding that
        // constant: each is the tool the `fn.partial` written in place is, the description,
        // the input left and the values it binds alike.
        let kit = r#"import "std:fn"

/// Labels a line of the log — ログ.
///
/// Parameters:
///   kind : What the line is about.
///   line : The line, as printed.
///
/// Returns the line, labelled.
label :: proc(kind: str, line: str) -> str {
  "[#{kind}] #{line}"
}

LABEL_BUILD :: fn.partial(label, kind="build — ビルド")
"#;
        let src = r#"import "ai:codex"
import "std:fn"
import "kit"

GREETING :: "hello — こんにちは"

/// Says a line to the log.
///
/// Parameters:
///   text : What to say.
///   loud : Whether to shout it ✓.
say :: proc(text: str, loud: bool) { }

SAY_HELLO :: fn.partial(say, text=GREETING)
KEPT :: SAY_HELLO

in_place :: agent(codex) { tools fn.partial(say, text=GREETING), fn.partial(kit.label, kind="build — ビルド") }
held :: agent(codex) { tools SAY_HELLO, kit.LABEL_BUILD }
chained :: agent(codex) { tools KEPT }
"#;
        let files = [("daemon.afk", src), ("kit/kit.afk", kit)];
        let config = crate::testload::config(&files);
        let tools = |name: &str| {
            let agent = config.agents.iter().find(|a| a.name == name);
            agent.expect("the agent").tools.clone()
        };
        let in_place = tools("in_place");
        assert_eq!(in_place.len(), 2, "two tools in place: {in_place:?}");
        assert_eq!(
            tools("held"),
            in_place,
            "a constant holding an fn.partial is the tool the fn.partial itself gives"
        );
        assert_eq!(
            tools("chained"),
            in_place[..1],
            "a constant holding that constant is the same tool"
        );
    }
}
