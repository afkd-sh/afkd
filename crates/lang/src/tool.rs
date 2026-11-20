//! A proc as an agent's tool (reference §7.6): what the agent is handed for each proc in its
//! `~tools`, the tool's name, its description and the JSON schema of what it takes, and the
//! shape its answer is written in. The checker builds it at load from the proc's declaration
//! and its `///` lines. Vendor-blind: a provider hands it to its CLI however the CLI takes
//! tools.

use serde_json::Value as Json;

use crate::consts::Value;
use crate::reply::ReplyShape;

/// The parameter of an agent of a declared kind, and of a call to one, that takes the
/// procs it calls as tools (reference §7.6).
pub(crate) const TOOLS: &str = "tools";

/// The tool a proc is (reference §7.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDef {
    /// Its name: the proc's, as declared, `run_check`.
    pub name: String,
    /// What it does: the proc's description, then a blank line and `Returns: ` with its
    /// `@return` text when it returns a value.
    pub description: String,
    /// What it takes: a struct of the proc's parameters an `fn.partial` does not set, in order,
    /// each described by its `@param` text.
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

/// A tool of an agent declared with `::`: what it is, and the proc it calls, known at load,
/// a [`Value::Proc`] or the [`Value::Bound`] an `fn.partial` gives.
#[derive(Debug, Clone, PartialEq, Eq)]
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
        let config = crate::testload::v2(&[("daemon.afk", src)]);
        let agent = config.agents.iter().find(|a| a.name == name);
        agent.expect("the agent").tools.clone()
    }

    #[test]
    fn a_tools_schema_is_its_parameters_each_described_as_a_field() {
        // Every JSON type a parameter takes, a defaulted positional one required as every
        // positional one is, a named-only one required without a default and optional with
        // one; each `@param` text on its property, joined with a described enum's or
        // struct's own as a struct field's is, continuation lines and unicode kept.
        let src = r#"import "ai:claude"

/// How sure a finding is.
Level :: enum { low, high }

/// Where a build stands.
Build :: enum {
  queued,
  /// Running, with the jobs left.
  running(int),
}

/// A directory — ディレクトリ.
Tree :: struct { name: str, kids: list[Tree] }

/// Files a finding about the code.
///   It is kept until the next run.
/// @param path Where, from the repo root — 日本.
/// @param level How sure.
/// @param build The build
///   it was seen in.
/// @param tree The directory.
/// @param scores Scores by file, per run.
/// @param note A note, if any.
/// @param line Which line.
/// @param reviewer Who looks next.
/// @param urgent Whether it jumps the queue ✓.
/// @return The finding's id.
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
            "Files a finding about the code.\n  It is kept until the next run.\n\n\
             Returns: The finding's id.",
            "the description ends with the @return text"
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
                    "enum": ["low", "high"],
                    "description": "How sure.\n\nHow sure a finding is.",
                },
                "build": {"$ref": "#/$defs/Build", "description": "The build\n  it was seen in."},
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
                        {"type": "string", "enum": ["queued"]},
                        {
                            "type": "object",
                            "properties": {"running": {"type": "integer"}},
                            "required": ["running"],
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
    fn a_bound_parameter_is_no_part_of_the_tool() {
        // A constant agent's tool of an `fn.partial`: the parameter it sets is left out of the
        // input, and the value it is bound to rides with the proc; a proc that returns
        // nothing has no `@return` text and no shape to write a value in.
        let src = r#"import "ai:codex"
import "std:fn"

GREETING :: "hello — こんにちは"

/// Says a line to the log.
/// @param text What to say.
/// @param loud Whether to shout it.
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
    fn a_name_that_holds_a_partial_is_the_tool_written_in_place() {
        // A constant holding an `fn.partial`, another package's, and a constant holding that
        // constant: each is the tool the `fn.partial` written in place is, the description,
        // the input left and the values it binds alike.
        let kit = r#"import "std:fn"

/// Labels a line of the log — ログ.
/// @param kind What the line is about.
/// @param line The line, as printed.
/// @return The line, labelled.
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
/// @param text What to say.
/// @param loud Whether to shout it ✓.
say :: proc(text: str, loud: bool) { }

SAY_HELLO :: fn.partial(say, text=GREETING)
KEPT :: SAY_HELLO

in_place :: agent(codex) { tools fn.partial(say, text=GREETING), fn.partial(kit.label, kind="build — ビルド") }
held :: agent(codex) { tools SAY_HELLO, kit.LABEL_BUILD }
chained :: agent(codex) { tools KEPT }
"#;
        let files = [("daemon.afk", src), ("kit/kit.afk", kit)];
        let config = crate::testload::v2(&files);
        let tools = |name: &str| {
            let agent = config.agents.iter().find(|a| a.name == name);
            agent.expect("the agent").tools.clone()
        };
        let in_place = tools("in_place");
        assert_eq!(in_place.len(), 2, "two tools in place: {in_place:?}");
        assert_eq!(
            tools("held"),
            in_place,
            "a constant holding an fn.partial is the tool written in place"
        );
        assert_eq!(
            tools("chained"),
            in_place[..1],
            "a constant holding that constant is the same tool"
        );
    }
}
