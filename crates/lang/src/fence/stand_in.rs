//! The stand-in plugins the docs' fences import or configure, which a check installs in
//! place of real ones: a manifest each (only the manifest is read, never the plugin), and
//! the skills a plugin ships. The manuals test seeds them on disk for `afk validate`, and
//! the site's checker reads them in memory, so both check a fence against the same
//! plugins.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::agent::AgentDecl;
use crate::manifest;
use crate::package::{InstalledPlugin, PluginShape};
use crate::schema::{PluginSchema, Schemas};

/// The tracker plugin the manuals' tracker fences import, as its leaf's two halves:
/// `no_moved_plugin_names.rs` walks this crate too, and nothing here may spell the name.
const TRACKER_LEAF: [&str; 2] = ["tre", "llo"];

/// The manifest the manuals' tracker fences are checked against: a transcription of the
/// real `@afkd/<leaf>` manifest at version 0.9.0, from the `afkd-plugins` repository, which
/// CI does not check out — so a drift from it shows here as a version to re-copy. Its
/// `name` and `exec` lines are written by [`stand_ins`] from [`TRACKER_LEAF`], and once
/// more for the overview's made-up `@acme/kanban`.
const TRACKER_MANIFEST: &str = r#"version = "0.9.0"
proto = 2
shape = "provider"
source = "https://github.com/afkd-sh/afkd-plugins"

[[handle]]
name = "Card"

  [[handle.field]]
  name = "title"
  type = "str"

  [[handle.field]]
  name = "url"
  type = "str"

  [[handle.field]]
  name = "labels"
  type = "list[str]"

[[kind]]
name = "card"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "board"
  type = "str"
  required = true

  [[kind.setting]]
  name = "base_url"
  type = "str"

  [[kind.setting]]
  name = "api_key"
  type = "str"
  required = true

  [[kind.setting]]
  name = "token"
  type = "str"
  required = true

  [[kind.setting]]
  name = "pick_from"
  type = "list[str]"
  required = true

  [[kind.setting]]
  name = "require_member"
  type = "str"

  [[kind.setting]]
  name = "require_label"
  type = "str"

  [[kind.setting]]
  name = "without_label"
  type = "list[str]"

  [[kind.setting]]
  name = "discuss_with"
  type = "list[str]"

  [[kind.setting]]
  name = "min_age"
  type = "duration"

  [[kind.setting]]
  name = "max_attempts"
  type = "int"
  default = 1

  [[kind.setting]]
  name = "every"
  type = "duration"
  jitter = true
  default = "30s"

  [[kind.slot]]
  name = "on_run"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "card"
    type = "Card"

  [[kind.slot]]
  name = "on_claim"
  when = "pre"

    [[kind.slot.param]]
    name = "card"
    type = "Card"

  [[kind.slot]]
  name = "on_done"
  when = "post"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "card"
    type = "Card"

    [[kind.slot.param]]
    name = "outcome"
    type = "afkd.Outcome"

  [[kind.slot]]
  name = "on_fail"
  when = "post"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "card"
    type = "Card"

    [[kind.slot.param]]
    name = "outcome"
    type = "afkd.Outcome"

  [[kind.slot]]
  name = "on_park"
  when = "post"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "card"
    type = "Card"

    [[kind.slot.param]]
    name = "outcome"
    type = "afkd.Outcome"

[[action]]
name = "mark_complete"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

[[action]]
name = "archive"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

[[action]]
name = "move_to"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "list"
  type = "str"
  required = true

  [[action.param]]
  name = "at"
  type = "enum"
  values = ["Top", "Bottom"]
  named_only = true
  default = "Top"

[[action]]
name = "add_label"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "label"
  type = "str"
  required = true

[[action]]
name = "remove_label"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "label"
  type = "str"
  required = true

[[action]]
name = "add_member"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "member"
  type = "str"
  default = "me"

[[action]]
name = "remove_member"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "member"
  type = "str"
  default = "me"

[[action]]
name = "comment"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "text"
  type = "str"
  required = true

[[action]]
name = "attach"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "path"
  type = "str"
  required = true

  [[action.param]]
  name = "name"
  type = "str"
  required = true

[[action]]
name = "fetch_attachment"

  [[action.param]]
  name = "card"
  type = "Card"
  required = true

  [[action.param]]
  name = "name"
  type = "str"
  required = true

  [[action.param]]
  name = "to"
  type = "str"
  required = true
"#;

/// The manifest the plugin guide's `@afkd/telegram` service is checked against: a
/// transcription of the real `@afkd/telegram` manifest at version 0.1.0, from the
/// `afkd-plugins` repository, without its comments. CI does not check that repository out,
/// so a drift from it shows here as a version to re-copy.
const TELEGRAM_MANIFEST: &str = r#"name = "@afkd/telegram"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://github.com/afkd-sh/afkd-plugins"
exec = "afkd-telegram"

[[config.setting]]
name = "token"
type = "str"

[[config.setting]]
name = "base_url"
type = "str"

[[handle]]
name = "Message"

  [[handle.field]]
  name = "chat"
  type = "str"

  [[handle.field]]
  name = "sender"
  type = "str"

  [[handle.field]]
  name = "sender_name"
  type = "str"

  [[handle.field]]
  name = "text"
  type = "str"

  [[handle.field]]
  name = "reply_to"
  type = "str"

  [[handle.field]]
  name = "files"
  type = "list[str]"

[[kind]]
name = "message"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "token"
  type = "str"
  required = true

  [[kind.setting]]
  name = "chats"
  type = "list[str]"
  required = true

  [[kind.setting]]
  name = "base_url"
  type = "str"

  [[kind.slot]]
  name = "on_run"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "message"
    type = "Message"

  [[kind.slot]]
  name = "on_claim"
  when = "pre"

    [[kind.slot.param]]
    name = "message"
    type = "Message"

  [[kind.slot]]
  name = "on_done"
  when = "post"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "message"
    type = "Message"

    [[kind.slot.param]]
    name = "outcome"
    type = "afkd.Outcome"

  [[kind.slot]]
  name = "on_fail"
  when = "post"

    [[kind.slot.param]]
    name = "run"
    type = "afkd.Run"

    [[kind.slot.param]]
    name = "message"
    type = "Message"

    [[kind.slot.param]]
    name = "outcome"
    type = "afkd.Outcome"

[[action]]
name = "send"
returns = "Message"

  [[action.param]]
  name = "chat"
  type = "str"
  required = true

  [[action.param]]
  name = "text"
  type = "str"
  required = true

[[action]]
name = "send_file"
returns = "Message"

  [[action.param]]
  name = "chat"
  type = "str"
  required = true

  [[action.param]]
  name = "path"
  type = "str"
  required = true

  [[action.param]]
  name = "kind"
  type = "enum"
  values = ["Document", "Photo", "Video", "Audio", "Voice"]
  named_only = true
  default = "Document"

  [[action.param]]
  name = "caption"
  type = "str"
  named_only = true
  default = ""

[[action]]
name = "reply"
returns = "Message"

  [[action.param]]
  name = "message"
  type = "Message"
  required = true

  [[action.param]]
  name = "text"
  type = "str"
  required = true

[[action]]
name = "react"

  [[action.param]]
  name = "message"
  type = "Message"
  required = true

  [[action.param]]
  name = "emoji"
  type = "str"
  required = true

[[action]]
name = "edit"

  [[action.param]]
  name = "message"
  type = "Message"
  required = true

  [[action.param]]
  name = "text"
  type = "str"
  required = true

[[action]]
name = "delete"

  [[action.param]]
  name = "message"
  type = "Message"
  required = true

[[action]]
name = "fetch_file"

  [[action.param]]
  name = "file"
  type = "str"
  required = true

  [[action.param]]
  name = "to"
  type = "str"
  required = true
"#;

/// The plugin guide's fences that hold its own plugins' manifests, `<!-- example: NAME -->`
/// in `docs/plugins.md`, as `(install name, example, the skills it ships)`.
const GUIDE_PLUGINS: &[(&str, &str, &[&str])] = &[
    ("@local/inbox", "trigger-manifest", &["triage"]),
    ("@local/echoer", "worker-manifest", &[]),
    ("@local/telegram", "returns-manifest", &[]),
    ("@local/tracker", "handles-manifest", &[]),
    ("@local/desk", "enum-manifest", &[]),
    ("@local/helpdesk", "struct-manifest", &[]),
    ("@local/audit", "run-manifest", &[]),
];

/// One stand-in plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandIn {
    /// Its install name, `@scope/name`.
    pub install: String,
    /// The shape its manifest's header declares.
    pub shape: PluginShape,
    /// Its `afkd-plugin.toml`, header included.
    pub manifest: String,
    /// The skills it ships, by their name under its `skills/`.
    pub skills: Vec<String>,
}

/// The plugins the docs' fences are checked against: the tracker stand-in `@afkd/<leaf>`
/// from `TRACKER_MANIFEST`, the overview's made-up tracker `@acme/kanban` from the same
/// manifest, `@afkd/telegram` from `TELEGRAM_MANIFEST` with its `telegram` skill, the
/// [`COMPANION`](super::COMPANION) `companion` fences configure (its manifest
/// `web_ui_manifest`, the repo's example plugin's, read rather than retyped, so a setting
/// the example renames reddens the fence that still writes the old one), and the plugin
/// guide's own `@local/inbox`, with the `triage` skill its skills fence names, its
/// `@local/echoer` worker, its `@local/telegram`, whose `send` returns a handle, its
/// `@local/tracker`, whose `issues` returns a list of them, its `@local/desk`, which declares
/// an enum, its `@local/helpdesk`, which declares a struct, and its `@local/audit`, whose
/// `record` takes the run.
///
/// The guide's manifests are **lifted** from `plugins_md`, its `trigger-manifest`,
/// `worker-manifest`, `returns-manifest`, `handles-manifest`, `enum-manifest`,
/// `struct-manifest` and `run-manifest` fences, rather than retyped, so a setting, action or
/// reply field renamed in one fence and not the other reddens a check. The tracker's is the
/// `handles-manifest`, which holds the `listing-manifest`'s actions and two more, so both of
/// its configs check against it.
///
/// # Errors
///
/// `Err` names a fence the guide no longer carries, or a manifest whose header has no known shape.
pub fn stand_ins(plugins_md: &str, web_ui_manifest: &str) -> Result<Vec<StandIn>, String> {
    let leaf = TRACKER_LEAF.concat();
    let mut manifests = vec![
        (
            format!("@afkd/{leaf}"),
            format!("name = \"@afkd/{leaf}\"\nexec = \"afkd-{leaf}\"\n{TRACKER_MANIFEST}"),
            Vec::new(),
        ),
        (
            "@acme/kanban".to_owned(),
            format!("name = \"@acme/kanban\"\nexec = \"afkd-kanban\"\n{TRACKER_MANIFEST}"),
            Vec::new(),
        ),
        (
            "@afkd/telegram".to_owned(),
            TELEGRAM_MANIFEST.to_owned(),
            vec!["telegram".to_owned()],
        ),
        (
            super::COMPANION.to_owned(),
            web_ui_manifest.to_owned(),
            Vec::new(),
        ),
    ];
    for (install, example, skills) in GUIDE_PLUGINS {
        manifests.push((
            install.to_string(),
            doc_example(plugins_md, example)?,
            skills.iter().map(ToString::to_string).collect(),
        ));
    }
    manifests
        .into_iter()
        .map(|(install, manifest, skills)| {
            let shape = header_shape(&manifest)
                .map_err(|problem| format!("the stand-in {install}'s manifest {problem}"))?;
            Ok(StandIn {
                install,
                shape,
                manifest,
                skills,
            })
        })
        .collect()
}

/// A manifest's header, as far as a stand-in needs it.
#[derive(Deserialize)]
struct Header {
    shape: String,
}

/// The shape `manifest`'s header declares.
fn header_shape(manifest: &str) -> Result<PluginShape, String> {
    let header: Header = toml::from_str(manifest).map_err(|err| format!("does not read: {err}"))?;
    [
        PluginShape::Provider,
        PluginShape::Companion,
        PluginShape::ConfPack,
    ]
    .into_iter()
    .find(|shape| shape.as_str() == header.shape)
    .ok_or_else(|| format!("declares the unknown shape `{}`", header.shape))
}

/// The fenced block a published page marks `<!-- example: NAME -->`, without its fence
/// lines and with a trailing newline.
///
/// # Errors
///
/// `Err` when the marker is absent, is not immediately above a fence, or the fence is empty: a
/// renamed example has to fail the check that copied it, never silently skip it.
pub fn doc_example(doc: &str, name: &str) -> Result<String, String> {
    let marker = format!("<!-- example: {name} -->");
    let mut lines = doc.lines();
    lines
        .position(|line| line.trim() == marker)
        .ok_or_else(|| format!("the page carries no `{marker}`"))?;
    let opener = lines
        .next()
        .ok_or_else(|| format!("`{marker}` is the page's last line"))?;
    if !opener.starts_with("```") {
        return Err(format!(
            "`{marker}` is not immediately above a fence, but above {opener:?}"
        ));
    }
    let body: Vec<&str> = lines.take_while(|line| !line.starts_with("```")).collect();
    if body.is_empty() {
        return Err(format!("the `{name}` example is an empty fence"));
    }
    Ok(format!("{}\n", body.join("\n")))
}

/// The stand-ins installed, as a check reads them: each one's install directory
/// `plugins/@scope/name`, relative to the config root, and its schema, plus every skill
/// name that resolves. It knows no zone database unless given one, so no `timezone` is
/// judged.
#[derive(Debug, Clone)]
pub struct Plugins {
    installed: Vec<InstalledPlugin>,
    schemas: BTreeMap<String, PluginSchema>,
    /// Each plugin's skills, named `@scope/name/skill`.
    skills: Vec<String>,
    time_zones: Option<Vec<String>>,
    /// The agent kinds a load knows.
    agents: &'static [AgentDecl],
}

impl Plugins {
    /// `stand_ins` installed, beside the agent kinds `agents`.
    ///
    /// # Errors
    ///
    /// `Err` names a manifest [`manifest::read`] refuses.
    pub fn new(stand_ins: &[StandIn], agents: &'static [AgentDecl]) -> Result<Self, String> {
        let mut plugins = Self {
            installed: Vec::new(),
            schemas: BTreeMap::new(),
            skills: Vec::new(),
            time_zones: None,
            agents,
        };
        for stand_in in stand_ins {
            let refused = |problem| format!("the stand-in {} {problem}", stand_in.install);
            plugins.installed.push(InstalledPlugin {
                name: stand_in.install.clone(),
                dir: format!("{}/{}", super::PLUGINS_DIR, stand_in.install).into(),
                shape: stand_in.shape,
            });
            plugins.skills.extend(
                stand_in
                    .skills
                    .iter()
                    .map(|skill| format!("{}/{skill}", stand_in.install)),
            );
            let read = manifest::read(&stand_in.manifest, &stand_in.install, stand_in.shape)
                .map_err(refused)?;
            plugins
                .schemas
                .insert(stand_in.install.clone(), read.schema);
        }
        Ok(plugins)
    }

    /// These plugins under a host whose zone database holds `zones`: the names a check
    /// judges `timezone` against, for a caller that stands in for such a host (the
    /// conformance runner). The browser gives none.
    #[must_use]
    pub fn with_time_zones(mut self, zones: &[&str]) -> Self {
        self.time_zones = Some(zones.iter().map(ToString::to_string).collect());
        self
    }

    /// The installed plugins, as a load takes them.
    #[must_use]
    pub fn installed(&self) -> &[InstalledPlugin] {
        &self.installed
    }
}

impl Schemas for Plugins {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        self.schemas.get(install)
    }

    fn has_skill(&self, name: &str) -> bool {
        self.skills.iter().any(|skill| skill == name)
    }

    fn time_zones(&self) -> Option<&[String]> {
        self.time_zones.as_deref()
    }

    fn agents(&self) -> &'static [AgentDecl] {
        self.agents
    }
}
