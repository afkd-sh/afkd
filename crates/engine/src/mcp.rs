//! The Model Context Protocol an agent's CLI reaches its tools by (reference §7.6): one
//! JSON-RPC message a line, read into the reply afkd sends or the tool call the agent asks
//! for. Pure: the server that moves the lines, and the call that runs a tool's proc, are
//! the caller's.
//!
//! afkd serves the four methods a tools-only server needs: `initialize`, `ping`,
//! `tools/list` and `tools/call`. A notification is answered with nothing, and any other
//! request with JSON-RPC's errors. While a tool call runs, afkd tells the CLI what it runs or
//! waits on with `notifications/progress`, so the CLI does not give up on a long one, and it
//! stops a call the CLI gives up on with `notifications/cancelled`.

use afkd_lang::ToolDef;
use serde_json::{json, Value as Json};

/// The name the server gives itself, and so the prefix of each tool's name the agent sees:
/// `mcp__afkd__run_check`.
pub const SERVER: &str = "afkd";

/// The protocol versions afkd speaks, oldest first: one a client asks for is answered with
/// itself, any other with the newest.
const VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

/// JSON-RPC's error for a line that is not JSON.
const PARSE_ERROR: i64 = -32_700;
/// JSON-RPC's error for JSON that is no request.
const INVALID_REQUEST: i64 = -32_600;
/// JSON-RPC's error for a method the server has not.
const METHOD_NOT_FOUND: i64 = -32_601;
/// JSON-RPC's error for parameters the method does not take: a tool afkd does not serve.
const INVALID_PARAMS: i64 = -32_602;

/// What afkd does with one line the agent's CLI sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Sends this line back.
    Reply(String),
    /// Runs tool `name` with `arguments`, sending [`progress`] under `progress` while it
    /// runs, then sends [`call_result`] for request `id`.
    Call {
        /// The request's id, which the result names.
        id: Json,
        /// The token the call's progress names: the one the request asked for in its
        /// `_meta`, else the request's id, which an MCP client asks for by default.
        progress: Json,
        /// The tool's name.
        name: String,
        /// The arguments the agent sent, as it sent them.
        arguments: Json,
    },
    /// Stops the tool call of request `id`, which the CLI has given up on, and sends nothing
    /// for it, its result included.
    Cancel {
        /// The id of the request the CLI cancelled.
        id: Json,
    },
    /// Sends nothing: a notification, or a response to nothing afkd asked.
    Nothing,
}

/// What afkd does with `line`, one message from an agent's CLI to a server of `tools`.
#[must_use]
pub fn answer(line: &str, tools: &[&ToolDef]) -> Answer {
    let Ok(message) = serde_json::from_str::<Json>(line) else {
        return Answer::Reply(error(&Json::Null, PARSE_ERROR, "the line is not JSON"));
    };
    let Some(request) = message.as_object() else {
        return Answer::Reply(error(&Json::Null, INVALID_REQUEST, "not a request"));
    };
    let id = request.get("id");
    let Some(method) = request.get("method").and_then(Json::as_str) else {
        // A response, or a request with no method, which has no answer to wait for.
        return match id {
            Some(id) if !request.contains_key("result") && !request.contains_key("error") => {
                Answer::Reply(error(id, INVALID_REQUEST, "a request names its method"))
            }
            _ => Answer::Nothing,
        };
    };
    let params = request.get("params");
    // A notification is answered with nothing, whatever it is; a cancel also stops its call.
    let Some(id) = id else {
        return match params.and_then(|params| params.get("requestId")) {
            Some(id) if method == "notifications/cancelled" => Answer::Cancel { id: id.clone() },
            _ => Answer::Nothing,
        };
    };
    match method {
        "initialize" => {
            let asked = params
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Json::as_str);
            let version = VERSIONS
                .iter()
                .find(|version| Some(**version) == asked)
                .unwrap_or(&VERSIONS[VERSIONS.len() - 1]);
            Answer::Reply(result(
                id,
                &json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
                }),
            ))
        }
        "ping" => Answer::Reply(result(id, &json!({}))),
        "tools/list" => {
            let listed: Vec<Json> = tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.input_schema(),
                    })
                })
                .collect();
            Answer::Reply(result(id, &json!({ "tools": listed })))
        }
        "tools/call" => {
            let name = params
                .and_then(|params| params.get("name"))
                .and_then(Json::as_str);
            match name {
                Some(name) if tools.iter().any(|tool| tool.name == name) => Answer::Call {
                    id: id.clone(),
                    progress: params
                        .and_then(|params| params.pointer("/_meta/progressToken"))
                        .unwrap_or(id)
                        .clone(),
                    name: name.to_owned(),
                    arguments: params
                        .and_then(|params| params.get("arguments"))
                        .cloned()
                        .unwrap_or(Json::Null),
                },
                Some(name) => Answer::Reply(error(
                    id,
                    INVALID_PARAMS,
                    &format!("afkd serves no tool {name}"),
                )),
                None => Answer::Reply(error(id, INVALID_PARAMS, "a tool call names its tool")),
            }
        }
        other => Answer::Reply(error(
            id,
            METHOD_NOT_FOUND,
            &format!("afkd serves no method {other}"),
        )),
    }
}

/// The line that answers tool call `id` with how it went: the text of the value it gave, no
/// content for a proc that returns nothing, or the error the agent reads.
#[must_use]
pub fn call_result(id: &Json, called: Result<Option<String>, String>) -> String {
    let answered = match called {
        Ok(Some(text)) => json!({"content": [{"type": "text", "text": text}], "isError": false}),
        Ok(None) => json!({"content": [], "isError": false}),
        Err(message) => json!({"content": [{"type": "text", "text": message}], "isError": true}),
    };
    result(id, &answered)
}

/// The line that tells the CLI how far a running tool call has got: its `progress`th note
/// under `token`, saying what it runs or waits on in `message`.
#[must_use]
pub fn progress(token: &Json, progress: u64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": token, "progress": progress, "message": message},
    })
    .to_string()
}

/// The line that answers request `id` with `value`.
fn result(id: &Json, value: &Json) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": value}).to_string()
}

/// The line that answers request `id` with JSON-RPC error `code` and `message`.
fn error(id: &Json, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

#[cfg(test)]
mod tests {
    use afkd_lang::{ReplyShape, ReplyStruct, Shape, ShapeField};
    use serde_json::{json, Value as Json};

    use super::*;

    /// The tool `run_check(name: str) -> bool`, described in unicode.
    fn run_check() -> ToolDef {
        ToolDef {
            name: "run_check".into(),
            description: "Runs one make target — 日本.\n\nReturns: Whether it passed.".into(),
            input: ReplyShape {
                shown: "run_check".into(),
                root: Shape::Struct(0),
                structs: vec![ReplyStruct {
                    name: "run_check".into(),
                    def: "run_check".into(),
                    fields: vec![ShapeField {
                        name: "name".into(),
                        shape: Shape::String,
                        description: Some("The make target.".into()),
                    }],
                    description: None,
                }],
                enums: Vec::new(),
            },
            required: vec![true],
            returns: None,
        }
    }

    /// The JSON of reply `answer`, which must be a line.
    fn replied(answer: Answer) -> Json {
        let Answer::Reply(line) = answer else {
            panic!("a reply: {answer:?}");
        };
        assert!(!line.contains('\n'), "one line: {line}");
        serde_json::from_str(&line).expect("a reply is JSON")
    }

    #[test]
    fn initialize_answers_with_the_version_asked_or_the_newest() {
        let tool = run_check();
        for (asked, answered) in [
            ("2024-11-05", "2024-11-05"),
            ("2025-03-26", "2025-03-26"),
            ("2025-06-18", "2025-06-18"),
            ("2099-01-01", "2025-06-18"),
        ] {
            let line = json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {"protocolVersion": asked, "capabilities": {}},
            });
            assert_eq!(
                replied(answer(&line.to_string(), &[&tool])),
                json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "result": {
                        "protocolVersion": answered,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "afkd", "version": env!("CARGO_PKG_VERSION")},
                    },
                }),
                "asked {asked}"
            );
        }
    }

    #[test]
    fn a_notification_and_a_response_are_answered_with_nothing() {
        for line in [
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"requestId":3}}"#,
            r#"{"jsonrpc":"2.0","id":9,"result":{}}"#,
        ] {
            assert_eq!(answer(line, &[]), Answer::Nothing, "{line}");
        }
    }

    #[test]
    fn a_cancel_names_the_call_it_stops() {
        for (id, reason) in [
            (json!(3), json!("timed out")),
            (json!("r-1 — 日本"), json!("the user gave up — 重い")),
        ] {
            let line = json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": reason},
            });
            assert_eq!(
                answer(&line.to_string(), &[]),
                Answer::Cancel { id: id.clone() },
                "{line}"
            );
        }
    }

    #[test]
    fn tools_list_names_each_tool_with_its_description_and_input() {
        let tool = run_check();
        let line = r#"{"jsonrpc":"2.0","id":"list-1","method":"tools/list"}"#;
        assert_eq!(
            replied(answer(line, &[&tool])),
            json!({
                "jsonrpc": "2.0",
                "id": "list-1",
                "result": {"tools": [{
                    "name": "run_check",
                    "description": "Runs one make target — 日本.\n\nReturns: Whether it passed.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "The make target."},
                        },
                        "required": ["name"],
                        "additionalProperties": false,
                    },
                }]},
            })
        );
    }

    #[test]
    fn tools_call_asks_for_a_known_tool_and_refuses_another() {
        let tool = run_check();
        let line = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"run_check","arguments":{"name":"lint — 日本"}}}"#;
        assert_eq!(
            answer(line, &[&tool]),
            Answer::Call {
                id: json!(4),
                progress: json!(4),
                name: "run_check".into(),
                arguments: json!({"name": "lint — 日本"}),
            }
        );
        let bare =
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_check"}}"#;
        assert_eq!(
            answer(bare, &[&tool]),
            Answer::Call {
                id: json!(5),
                progress: json!(5),
                name: "run_check".into(),
                arguments: Json::Null,
            },
            "a call without arguments has none"
        );
        let unknown = r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"rm_rf"}}"#;
        assert_eq!(
            replied(answer(unknown, &[&tool])),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "error": {"code": -32602, "message": "afkd serves no tool rm_rf"},
            })
        );
    }

    #[test]
    fn a_calls_progress_goes_under_the_token_it_asked_for_else_its_id() {
        let tool = run_check();
        let cases = [
            (
                json!({"name": "run_check", "_meta": {"progressToken": "bau — 日本"}}),
                json!(8),
                json!("bau — 日本"),
            ),
            (
                json!({"name": "run_check", "_meta": {"progressToken": 12}}),
                json!("call-8"),
                json!(12),
            ),
            (json!({"name": "run_check"}), json!(8), json!(8)),
            (
                json!({"name": "run_check"}),
                json!("call-8"),
                json!("call-8"),
            ),
            (
                json!({"name": "run_check", "_meta": {}}),
                json!("call-8"),
                json!("call-8"),
            ),
        ];
        for (params, id, token) in cases {
            let line =
                json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params});
            let Answer::Call { progress, .. } = answer(&line.to_string(), &[&tool]) else {
                panic!("a call: {line}");
            };
            assert_eq!(progress, token, "{line}");
        }
    }

    #[test]
    fn a_progress_line_names_its_token_count_and_message() {
        let line = progress(&json!("bau — 日本"), 3, "waits on queue build — 重い");
        assert!(!line.contains('\n'), "one line: {line}");
        assert_eq!(
            serde_json::from_str::<Json>(&line).expect("JSON"),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": "bau — 日本",
                    "progress": 3,
                    "message": "waits on queue build — 重い",
                },
            })
        );
        assert_eq!(
            serde_json::from_str::<Json>(&progress(&json!(7), 1, "runs cargo test")).expect("JSON")
                ["params"]["progressToken"],
            7,
            "a number token stays a number"
        );
    }

    #[test]
    fn ping_an_unknown_method_and_a_line_that_is_no_request_are_answered() {
        let cases = [
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
            ),
            (
                r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "error": {"code": -32601, "message": "afkd serves no method resources/list"},
                }),
            ),
            (
                "not json — 日本",
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": "the line is not JSON"},
                }),
            ),
            (
                "[1, 2]",
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32600, "message": "not a request"},
                }),
            ),
            (
                r#"{"jsonrpc":"2.0","id":3}"#,
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "error": {"code": -32600, "message": "a request names its method"},
                }),
            ),
        ];
        for (line, want) in cases {
            assert_eq!(replied(answer(line, &[])), want, "{line}");
        }
    }

    #[test]
    fn a_call_result_is_text_no_content_or_an_error() {
        let id = json!(7);
        let read = |line: String| -> Json { serde_json::from_str(&line).expect("JSON") };
        assert_eq!(
            read(call_result(
                &id,
                Ok(Some(r#"{"ok":true,"log":"✓ 日本"}"#.into()))
            )),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "result": {
                    "content": [{"type": "text", "text": "{\"ok\":true,\"log\":\"✓ 日本\"}"}],
                    "isError": false,
                },
            })
        );
        assert_eq!(
            read(call_result(&id, Ok(None))),
            json!({"jsonrpc": "2.0", "id": 7, "result": {"content": [], "isError": false}})
        );
        assert_eq!(
            read(call_result(&id, Err("daemon.afk:12: no make".into()))),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "result": {
                    "content": [{"type": "text", "text": "daemon.afk:12: no make"}],
                    "isError": true,
                },
            })
        );
    }
}
