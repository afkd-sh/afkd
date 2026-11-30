//! The MCP servers claude would load for a work dir, and the ones an agent's `allow` names.
//! An agent with an `allow` is launched with `--strict-mcp-config` and only the servers its
//! `allow` names, taken from the configurations claude would otherwise have read, so an
//! unnamed server is never started (reference §7.2).

use std::collections::BTreeMap;
use std::path::Path;

use afkd_lang::schema::item_tool;
use serde_json::Value;

/// The prefix of every MCP tool's name: `mcp__<server>__<tool>`.
const PREFIX: &str = "mcp__";

/// The separator of a tool's server and its name.
const SEP: &str = "__";

/// The `allow` item that names an MCP server no configuration sets up: carries the name the
/// item gives the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnknownServerError(pub String);

impl std::fmt::Display for UnknownServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "allow names MCP server \"{}\", which no MCP configuration sets up",
            self.0
        )
    }
}

impl std::error::Error for UnknownServerError {}

/// The servers claude would load for `work_dir`, by the name each is set up under: the three
/// scopes `claude mcp add` writes, each server taken whole from the scope that wins, local
/// over project over user.
///
/// - local: `projects[<work dir>].mcpServers` in `claude_json`;
/// - project: `mcpServers` in `<work dir>/.mcp.json`;
/// - user: the top-level `mcpServers` in `claude_json`.
///
/// A file that is not there counts as empty, and so does no `claude_json` at all.
///
/// # Errors
///
/// Returns a message naming the file when one cannot be read or does not hold what claude
/// reads from it.
pub(crate) fn configured_servers(
    work_dir: &Path,
    claude_json: Option<&Path>,
) -> Result<BTreeMap<String, Value>, String> {
    let user_file = match claude_json {
        Some(file) => read(file)?,
        None => None,
    };
    let project_file = work_dir.join(".mcp.json");
    let project = read(&project_file)?;

    let mut servers = BTreeMap::new();
    if let (Some(root), Some(file)) = (&user_file, claude_json) {
        servers.extend(servers_of(root, file, "mcpServers")?);
    }
    if let Some(root) = &project {
        servers.extend(servers_of(root, &project_file, "mcpServers")?);
    }
    if let (Some(root), Some(file)) = (&user_file, claude_json) {
        if let Some(local) = local_of(root, file, work_dir)? {
            servers.extend(servers_of(local, file, "mcpServers")?);
        }
    }
    Ok(servers)
}

/// The JSON `file` holds, or `None` when it is not there.
fn read(file: &Path) -> Result<Option<Value>, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", file.display())),
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|err| format!("{}: not valid JSON: {err}", file.display()))?;
    if !value.is_object() {
        return Err(format!(
            "{}: not valid: its top level is not an object",
            file.display()
        ));
    }
    Ok(Some(value))
}

/// The `projects` entry of `root` for `work_dir`, when it has one.
fn local_of<'a>(
    root: &'a Value,
    file: &Path,
    work_dir: &Path,
) -> Result<Option<&'a Value>, String> {
    let Some(projects) = root.get("projects").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(projects) = projects.as_object() else {
        return Err(format!(
            "{}: not valid: \"projects\" is not an object",
            file.display()
        ));
    };
    let Some(entry) = work_dir.to_str().and_then(|dir| projects.get(dir)) else {
        return Ok(None);
    };
    if entry.is_null() {
        return Ok(None);
    }
    if !entry.is_object() {
        return Err(format!(
            "{}: not valid: the \"projects\" entry of {} is not an object",
            file.display(),
            work_dir.display()
        ));
    }
    Ok(Some(entry))
}

/// The servers of `holder[key]`, none when it is not set.
fn servers_of(
    holder: &Value,
    file: &Path,
    key: &str,
) -> Result<serde_json::Map<String, Value>, String> {
    match holder.get(key) {
        None | Some(Value::Null) => Ok(serde_json::Map::new()),
        Some(Value::Object(servers)) => Ok(servers.clone()),
        Some(_) => Err(format!(
            "{}: not valid: \"{key}\" is not an object",
            file.display()
        )),
    }
}

/// The name claude gives a server's tools: each UTF-16 unit outside `[A-Za-z0-9_-]` becomes
/// `_`, as claude's own pattern does.
fn normalized(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n('_', c.len_utf16()));
        }
    }
    out
}

/// The servers of `servers` that an `mcp__` item of `allow` names, a tool's full name
/// (`mcp__tracker__create_pull_request`) or a server's wildcard (`mcp__tracker__*`); an item
/// that is not an MCP tool names none. A server's name is matched as claude spells it, with
/// the longest name winning where several fit.
///
/// # Errors
///
/// Returns the [`UnknownServerError`] of the first item that names a server `servers` lacks.
pub(crate) fn select(
    allow: &[String],
    servers: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, UnknownServerError> {
    let spelled: Vec<(String, &String)> = servers
        .keys()
        .map(|name| (normalized(name), name))
        .collect();
    let mut kept = BTreeMap::new();
    for item in allow {
        let Some(rest) = item_tool(item).strip_prefix(PREFIX) else {
            continue;
        };
        let named = spelled
            .iter()
            .filter(|(spelling, _)| {
                rest == spelling
                    || rest
                        .strip_prefix(spelling.as_str())
                        .is_some_and(|tail| tail.starts_with(SEP))
            })
            .fold(None::<&(String, &String)>, |best, found| match best {
                Some(best) if best.0.len() >= found.0.len() => Some(best),
                _ => Some(found),
            });
        let Some((_, name)) = named else {
            let given = rest.split_once(SEP).map_or(rest, |(name, _)| name);
            return Err(UnknownServerError(given.to_owned()));
        };
        if let Some(entry) = servers.get(*name) {
            kept.insert((*name).clone(), entry.clone());
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).into()).collect()
    }

    fn server(command: &str) -> Value {
        json!({"type": "stdio", "command": command, "args": []})
    }

    /// A work dir and a `.claude.json` beside it, under a directory whose name is unicode.
    fn host() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().expect("a temp dir");
        let work = temp.path().join("répo 日本");
        std::fs::create_dir_all(&work).expect("a work dir");
        let claude_json = temp.path().join("hôme").join(".claude.json");
        std::fs::create_dir_all(claude_json.parent().expect("a parent")).expect("a home");
        (temp, work, claude_json)
    }

    #[test]
    fn a_missing_file_counts_as_empty() {
        let (_temp, work, claude_json) = host();
        assert_eq!(
            configured_servers(&work, Some(&claude_json)),
            Ok(BTreeMap::new())
        );
        assert_eq!(configured_servers(&work, None), Ok(BTreeMap::new()));
    }

    #[test]
    fn local_beats_project_beats_user_and_each_entry_is_whole() {
        let (_temp, work, claude_json) = host();
        let dir = work.to_str().expect("utf-8").to_owned();
        std::fs::write(
            &claude_json,
            json!({
                "mcpServers": {
                    "all": server("user-all"),
                    "pu": server("user-pu"),
                    "lu": {"type": "stdio", "command": "user-lu", "env": {"A": "1"}},
                    "only_user": server("user-only"),
                },
                "projects": {
                    dir: {"mcpServers": {
                        "all": server("local-all"),
                        "lu": {"type": "http", "url": "https://l.example/ü"},
                    }},
                    "/elsewhere": {"mcpServers": {"other": server("other")}},
                },
            })
            .to_string(),
        )
        .expect("write");
        std::fs::write(
            work.join(".mcp.json"),
            json!({"mcpServers": {
                "all": server("project-all"),
                "pu": {"command": "project-pu"},
                "only_project": server("project-only"),
            }})
            .to_string(),
        )
        .expect("write");

        let servers = configured_servers(&work, Some(&claude_json)).expect("reads");
        let expected = BTreeMap::from([
            ("all".to_owned(), server("local-all")),
            (
                "lu".to_owned(),
                json!({"type": "http", "url": "https://l.example/ü"}),
            ),
            ("pu".to_owned(), json!({"command": "project-pu"})),
            ("only_user".to_owned(), server("user-only")),
            ("only_project".to_owned(), server("project-only")),
        ]);
        assert_eq!(servers, expected);
    }

    #[test]
    fn a_malformed_file_is_an_error_naming_it() {
        let (_temp, work, claude_json) = host();
        let project = work.join(".mcp.json");
        for (file, text) in [
            (&claude_json, "{ not json"),
            (&claude_json, "[]"),
            (&claude_json, r#"{"mcpServers": []}"#),
            (&claude_json, r#"{"projects": 3}"#),
            (&project, "{\"mcpServers\": {"),
            (&project, r#"{"mcpServers": "x"}"#),
        ] {
            let _ = std::fs::remove_file(&claude_json);
            let _ = std::fs::remove_file(&project);
            std::fs::write(file, text).expect("write");
            let Err(message) = configured_servers(&work, Some(&claude_json)) else {
                panic!("{text} reads");
            };
            assert!(
                message.starts_with(&file.display().to_string()),
                "{text}: {message}"
            );
        }
    }

    #[test]
    fn the_local_entry_is_of_a_malformed_shape_only_for_this_work_dir() {
        let (_temp, work, claude_json) = host();
        std::fs::write(
            &claude_json,
            r#"{"projects": {"/elsewhere": 3, "/also": {"mcpServers": 4}}}"#,
        )
        .expect("write");
        assert_eq!(
            configured_servers(&work, Some(&claude_json)),
            Ok(BTreeMap::new())
        );
        let dir = work.to_str().expect("utf-8");
        std::fs::write(&claude_json, json!({"projects": {dir: 3}}).to_string()).expect("write");
        assert!(configured_servers(&work, Some(&claude_json)).is_err());
    }

    fn catalog(names: &[&str]) -> BTreeMap<String, Value> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), server(name)))
            .collect()
    }

    fn names(kept: &BTreeMap<String, Value>) -> Vec<&str> {
        kept.keys().map(String::as_str).collect()
    }

    #[test]
    fn an_item_names_a_server_by_a_full_tool_name_or_a_wildcard() {
        let servers = catalog(&["tracker", "jira", "linear"]);
        let kept = select(
            &owned(&[
                "Read",
                "Bash(make *)",
                "mcp__tracker__*",
                "mcp__jira__create_issue",
            ]),
            &servers,
        )
        .expect("selects");
        assert_eq!(names(&kept), ["jira", "tracker"]);
        assert_eq!(kept["tracker"], server("tracker"));

        let kept = select(&owned(&["Read", "Edit", "WebFetch"]), &servers).expect("selects");
        assert!(kept.is_empty(), "no MCP item names no server");
        let kept = select(&[], &servers).expect("selects");
        assert!(kept.is_empty());

        // The server alone, and the same server named twice, count once.
        let kept = select(
            &owned(&["mcp__linear", "mcp__linear__a", "mcp__linear__*"]),
            &servers,
        )
        .expect("selects");
        assert_eq!(names(&kept), ["linear"]);
    }

    #[test]
    fn a_servers_name_is_matched_as_claude_spells_it() {
        // `ünï` is `_n_` to claude, `日本-x` is `__-x`, and `🦀`, two UTF-16 units, is `__`.
        let servers = catalog(&["my.server", "two words", "a__b", "a", "ünï", "日本-x", "🦀"]);
        let pick =
            |item: &str| select(&owned(&[item]), &servers).map(|kept| names(&kept).join(","));
        let found = |name: &str| Ok(name.to_owned());
        assert_eq!(pick("mcp__my_server__*"), found("my.server"));
        assert_eq!(pick("mcp__two_words__go"), found("two words"));
        assert_eq!(pick("mcp__a__x"), found("a"));
        assert_eq!(pick("mcp__a__b__tool"), found("a__b"), "the longest wins");
        assert_eq!(pick("mcp__a__b"), found("a__b"));
        assert_eq!(pick("mcp__a__c__d"), found("a"));
        assert_eq!(pick("mcp___n___t"), found("ünï"));
        assert_eq!(pick("mcp____-x__t"), found("日本-x"));
        assert_eq!(pick("mcp______t"), found("🦀"));
        assert_eq!(
            pick("mcp__ünï__t"),
            Err(UnknownServerError("ünï".to_owned())),
            "the name as written is not the name claude spells"
        );
        assert_eq!(
            pick("mcp__my.server__t"),
            Err(UnknownServerError("my.server".to_owned()))
        );
    }

    #[test]
    fn an_unknown_server_is_named_as_the_item_gives_it() {
        let servers = catalog(&["tracker"]);
        for (item, given) in [
            ("mcp__jira__*", "jira"),
            ("mcp__jira", "jira"),
            ("mcp__jïra__create", "jïra"),
            ("mcp__tracker2__x", "tracker2"),
            ("mcp__gith__x", "gith"),
            ("mcp__*", "*"),
        ] {
            assert_eq!(
                select(&owned(&["Read", "mcp__tracker__*", item]), &servers),
                Err(UnknownServerError(given.to_owned())),
                "{item}"
            );
        }
        // A rule on an MCP tool counts by its tool.
        assert_eq!(
            select(&owned(&["mcp__tracker__merge(x)"]), &servers).map(|kept| kept.len()),
            Ok(1)
        );
    }
}
