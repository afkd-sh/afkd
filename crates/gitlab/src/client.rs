//! The mockable GitLab client seam both triggers drive, the plain value types it
//! exchanges, the typed [`GitlabError`], the **real [`Gitlab`] HTTP client** over
//! the `/api/v4` surface, and a `#[cfg(test)]` in-memory `MockClient` for offline
//! tests.
//!
//! All GitLab-specific knowledge lives here — every `/api/v4` endpoint path, every
//! request payload, the `PRIVATE-TOKEN` auth, the project-id encoding, and the
//! RFC-3339 + JSON parsing — so the version-drift blast radius is **one file**
//! (ADR-0041). Each endpoint carries a citing comment to docs.gitlab.com so a drift
//! fix is a one-place edit.
//!
//! GitLab diverges from the Gitea template in the deepest places: identity is an
//! id **and** a username ([`User`]), issues and merge requests live under distinct
//! path segments (an internal [`ItemKind`] threads the choice), assignment writes
//! numeric ids (`assignee_ids`), the whole lifecycle rides one `PUT`, and MR
//! feedback is **notes** — there is no Gitea-style review list. A project id is a
//! numeric id or a URL-encoded path-with-namespace ([`encode_project`]).
//!
//! The seam ([`GitlabClient`]) carries only what the triggers need, **by meaning**;
//! the REST shape stays confined to the [`Gitlab`] adapter. The blocking [`ureq`]
//! client matches afkd's threads/sync runtime (no async); the response *parsing* is
//! split into pure functions tested with no network, and the HTTP layer itself is
//! exercised only against a loopback `Stub` (no external host).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use thiserror::Error;

/// A project coordinate: the raw `project` setting (a numeric id or a
/// path-with-namespace), which knows how to render itself as the `:id` path segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    raw: String,
}

impl Project {
    /// Wrap a raw `project` setting value.
    pub fn new(raw: impl Into<String>) -> Self {
        Self { raw: raw.into() }
    }

    /// The raw setting, as written (the `GITLAB_PROJECT` env value and the
    /// in-flight-key component).
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The `:id` path segment: an all-digit id passes through; any other value
    /// (a path-with-namespace) is percent-encoded so `group/subgroup/widgets`
    /// becomes `group%2Fsubgroup%2Fwidgets`.
    pub fn encoded(&self) -> String {
        encode_project(&self.raw)
    }
}

/// A GitLab user, identified by numeric **id** and **username**. Assignment writes
/// ids (`assignee_ids`), so the claim compares by id; the `author_me` filter and
/// the note-author watermark compare by username. This id+username identity is the
/// deepest divergence from Gitea's login-only user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct User {
    /// The user's numeric id (what assignment writes and the claim compares).
    pub id: u64,
    /// The user's username handle (the `author_me` / note-author comparison).
    pub username: String,
}

/// Which resource an item is: an issue or a merge request. Threaded through the
/// claim/lifecycle so one set of methods drives both of GitLab's distinct
/// `/issues/:iid` and `/merge_requests/:iid` paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// An issue (`/projects/:id/issues/:iid`).
    Issue,
    /// A merge request (`/projects/:id/merge_requests/:iid`).
    MergeRequest,
}

impl ItemKind {
    /// The path segment for this kind (`issues` / `merge_requests`).
    pub fn path(&self) -> &'static str {
        match self {
            ItemKind::Issue => "issues",
            ItemKind::MergeRequest => "merge_requests",
        }
    }
}

/// An issue: the unit of work the issue trigger turns into a run. Labels are held
/// by **name** (removal is by name) and assignees by id+username.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The project-scoped issue id (`iid`), the natural work-unit id.
    pub iid: u64,
    /// The issue title (the first line of the task brief).
    pub title: String,
    /// The issue description/body (the task brief; empty when absent).
    pub body: String,
    /// The issue state (`opened`/`closed`).
    pub state: String,
    /// The names of the labels currently on the issue.
    pub labels: Vec<String>,
    /// The users currently assigned to the issue.
    pub assignees: Vec<User>,
}

impl Issue {
    /// Whether the issue carries a label named `name`.
    pub fn has_label(&self, name: &str) -> bool {
        self.labels.iter().any(|l| l == name)
    }
}

/// A merge request: the unit of work the MR-review trigger iterates. `source_branch`
/// is threaded into the run so a prompted `git fetch`/checkout reconstructs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRequest {
    /// The project-scoped MR id (`iid`).
    pub iid: u64,
    /// The MR title.
    pub title: String,
    /// The MR description/body.
    pub body: String,
    /// The MR's source branch (the pushed branch the iteration run checks out).
    pub source_branch: String,
    /// The MR author (matched by username against the bot for `author_me`).
    pub author: User,
    /// The MR state (`opened`/`merged`/`closed`).
    pub state: String,
    /// The names of the labels currently on the MR.
    pub labels: Vec<String>,
    /// The users currently assigned to the MR.
    pub assignees: Vec<User>,
}

/// A merge-request **note** (comment), with its author and last-update time (the
/// `updated_at` the watermark compares). GitLab has no Gitea-style review list, so
/// notes are the only MR feedback the seam reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The note's stable id.
    pub id: u64,
    /// The note body.
    pub body: String,
    /// The note author.
    pub author: User,
    /// When the note was last updated, as the forge reports it (RFC-3339).
    pub updated_at: SystemTime,
}

/// A failure reaching GitLab, tagged with the stage it struck so a swallowed poll
/// error logs *where* it happened (mirroring Gitea's `GiteaError`).
#[derive(Debug, Error)]
pub enum GitlabError {
    /// The forge answered with a non-success HTTP status.
    #[error("gitlab {stage}: forge returned status {status}")]
    Status {
        /// The stage of work the call belonged to (e.g. `list issues`).
        stage: &'static str,
        /// The HTTP status code returned.
        status: u16,
    },
    /// The request never produced a response (connection/transport failure).
    #[error("gitlab {stage}: no response ({reason})")]
    Transport {
        /// The stage of work the call belonged to.
        stage: &'static str,
        /// A human-readable transport reason (built URL-free, so no token leaks).
        reason: String,
    },
    /// The response body could not be decoded into the expected shape.
    #[error("gitlab {stage}: undecodable response ({reason})")]
    Decode {
        /// The stage of work the call belonged to.
        stage: &'static str,
        /// A human-readable decode reason.
        reason: String,
    },
}

impl GitlabError {
    /// The stage label this error was tagged with (for swallowed-poll logging).
    pub fn stage(&self) -> &'static str {
        match self {
            GitlabError::Status { stage, .. }
            | GitlabError::Transport { stage, .. }
            | GitlabError::Decode { stage, .. } => stage,
        }
    }
}

/// The GitLab operations the triggers need, by meaning (not by REST shape).
///
/// `Send + Sync` because each trigger shares one client across its poll loop and
/// the background unit threads it launches.
pub trait GitlabClient: Send + Sync {
    /// Resolve the authenticated user (id + username) — `GET /user`.
    fn current_user(&self) -> Result<User, GitlabError>;

    /// List a project's issues filtered by `state` and (comma-separated) `labels` —
    /// `GET /projects/:id/issues?state&labels`.
    fn list_issues(
        &self,
        project: &Project,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GitlabError>;

    /// List a project's open merge requests —
    /// `GET /projects/:id/merge_requests?state=opened`.
    fn list_open_mrs(&self, project: &Project) -> Result<Vec<MergeRequest>, GitlabError>;

    /// Read the assignees of one item (the claim re-read) —
    /// `GET /projects/:id/{issues|merge_requests}/:iid`.
    fn get_assignees(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
    ) -> Result<Vec<User>, GitlabError>;

    /// Replace an item's assignees (by id) —
    /// `PUT /projects/:id/{issues|merge_requests}/:iid { assignee_ids }`.
    fn set_assignees(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        ids: &[u64],
    ) -> Result<(), GitlabError>;

    /// Add a label (by name) to an item —
    /// `PUT /projects/:id/{issues|merge_requests}/:iid { add_labels }`.
    fn add_label(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        name: &str,
    ) -> Result<(), GitlabError>;

    /// Remove one label (by name) from an item —
    /// `PUT /projects/:id/{issues|merge_requests}/:iid { remove_labels }`.
    fn remove_label(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        name: &str,
    ) -> Result<(), GitlabError>;

    /// Set an item's state via a state event (`close`) —
    /// `PUT /projects/:id/{issues|merge_requests}/:iid { state_event }`.
    fn set_state(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        event: &str,
    ) -> Result<(), GitlabError>;

    /// List an MR's notes — `GET /projects/:id/merge_requests/:iid/notes`.
    fn list_mr_notes(&self, project: &Project, iid: u64) -> Result<Vec<Note>, GitlabError>;

    /// Post a literal comment (note) on an item —
    /// `POST /projects/:id/{issues|merge_requests}/:iid/notes { body }`.
    fn post_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        text: &str,
    ) -> Result<(), GitlabError>;
}

/// Sharing a client behind an [`Arc`](std::sync::Arc) keeps it a [`GitlabClient`],
/// so a caller can retain a handle while also handing a trigger a boxed client.
impl<T: GitlabClient> GitlabClient for std::sync::Arc<T> {
    fn current_user(&self) -> Result<User, GitlabError> {
        (**self).current_user()
    }
    fn list_issues(
        &self,
        project: &Project,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GitlabError> {
        (**self).list_issues(project, state, labels)
    }
    fn list_open_mrs(&self, project: &Project) -> Result<Vec<MergeRequest>, GitlabError> {
        (**self).list_open_mrs(project)
    }
    fn get_assignees(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
    ) -> Result<Vec<User>, GitlabError> {
        (**self).get_assignees(project, kind, iid)
    }
    fn set_assignees(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        ids: &[u64],
    ) -> Result<(), GitlabError> {
        (**self).set_assignees(project, kind, iid, ids)
    }
    fn add_label(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        name: &str,
    ) -> Result<(), GitlabError> {
        (**self).add_label(project, kind, iid, name)
    }
    fn remove_label(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        name: &str,
    ) -> Result<(), GitlabError> {
        (**self).remove_label(project, kind, iid, name)
    }
    fn set_state(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        event: &str,
    ) -> Result<(), GitlabError> {
        (**self).set_state(project, kind, iid, event)
    }
    fn list_mr_notes(&self, project: &Project, iid: u64) -> Result<Vec<Note>, GitlabError> {
        (**self).list_mr_notes(project, iid)
    }
    fn post_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        text: &str,
    ) -> Result<(), GitlabError> {
        (**self).post_comment(project, kind, iid, text)
    }
}

/// Resolve a configured `base_url` to the `/api/v4` root every endpoint hangs off.
/// Empty falls back to `https://gitlab.com`; a trailing slash is trimmed; cloud and
/// self-managed are identical (both under `/api/v4`).
pub fn gitlab_api_base(base_url: &str) -> String {
    let b = base_url.trim();
    let root = if b.is_empty() {
        "https://gitlab.com"
    } else {
        b.trim_end_matches('/')
    };
    format!("{root}/api/v4")
}

/// Render a `project` value as its `:id` path segment: an all-ASCII-digit id passes
/// through; anything else (a path-with-namespace) is percent-encoded, escaping every
/// byte outside the unreserved set (`A–Z a–z 0–9 - _ . ~`), so `group/widgets`
/// becomes `group%2Fwidgets`.
pub(crate) fn encode_project(project: &str) -> String {
    if !project.is_empty() && project.bytes().all(|b| b.is_ascii_digit()) {
        return project.to_string();
    }
    let mut out = String::with_capacity(project.len());
    for b in project.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// How long a forge call waits to establish a connection before giving up. A
/// wedged socket must not park a unit thread forever (it would never reach the
/// in-flight slot release), so even the "healthy" budget is finite.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a forge call waits for the response (read/write) before giving up.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A [`GitlabClient`] backed by the GitLab `/api/v4` REST API.
pub struct Gitlab {
    /// The resolved `/api/v4` root.
    base: String,
    token: String,
    /// A timeout-configured agent: every call rides finite connect/read/write
    /// budgets so a wedged forge request becomes an error rather than a hang.
    agent: ureq::Agent,
}

impl Gitlab {
    /// A client authenticating against `base_url` (empty → `https://gitlab.com`)
    /// with `token` as the `PRIVATE-TOKEN` header. The `/api/v4` root is computed
    /// once here via [`gitlab_api_base`].
    pub fn new(base_url: impl AsRef<str>, token: impl Into<String>) -> Self {
        Self::with_timeouts(
            base_url,
            token,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_READ_TIMEOUT,
        )
    }

    /// As [`new`](Self::new) but with explicit connect/read timeouts. The `read`
    /// budget bounds the write side too.
    pub fn with_timeouts(
        base_url: impl AsRef<str>,
        token: impl Into<String>,
        connect: Duration,
        read: Duration,
    ) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(connect)
            .timeout_read(read)
            .timeout_write(read)
            // Disable connection pooling. ureq clears a pooled socket's read
            // timeout in `Stream::reset` and only re-arms one for a fresh
            // connect or an overall `.timeout()` deadline — so a *recycled*
            // connection reads unbounded and one silent peer parks the thread
            // forever. With no idle pool every call is a fresh connect, which
            // arms `timeout_read` above, so the read budget holds on every
            // request (and peer-closed sockets are dropped, not left CLOSE-WAIT).
            .max_idle_connections(0)
            .build();
        Self {
            base: gitlab_api_base(base_url.as_ref()),
            token: token.into(),
            agent,
        }
    }

    /// The absolute URL for an `/api/v4`-relative `path`.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The `/projects/:id/{path}/:iid` URL for an item.
    fn item_url(&self, project: &Project, kind: ItemKind, iid: u64) -> String {
        self.url(&format!(
            "/projects/{}/{}/{iid}",
            project.encoded(),
            kind.path()
        ))
    }

    /// GET `path` with `PRIVATE-TOKEN` auth, returning the body text.
    fn get(&self, stage: &'static str, path: &str) -> Result<String, GitlabError> {
        let req = self
            .agent
            .get(&self.url(path))
            .set("PRIVATE-TOKEN", &self.token);
        body(stage, req.call())
    }

    /// PUT `payload` to an item's path (the one-call lifecycle write).
    fn put_item(
        &self,
        stage: &'static str,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        payload: &Value,
    ) -> Result<(), GitlabError> {
        let req = self
            .agent
            .request("PUT", &self.item_url(project, kind, iid))
            .set("PRIVATE-TOKEN", &self.token);
        send_json(stage, req, payload).map(|_| ())
    }
}

/// Send a JSON `payload` as the request body with the right content type, mapping
/// the outcome onto a [`GitlabError`] and reading the body text. We serialize via
/// `serde_json` and `send_string` rather than ureq's `send_json` (which needs
/// ureq's `json` feature), keeping the dep set minimal.
fn send_json(
    stage: &'static str,
    req: ureq::Request,
    payload: &Value,
) -> Result<String, GitlabError> {
    let result = req
        .set("Content-Type", "application/json")
        .send_string(&payload.to_string());
    body(stage, result)
}

/// Execute a built request, mapping ureq's outcome onto a [`GitlabError`] and
/// reading the body text.
fn body(
    stage: &'static str,
    result: Result<ureq::Response, ureq::Error>,
) -> Result<String, GitlabError> {
    match result {
        Ok(resp) => resp.into_string().map_err(|e| GitlabError::Decode {
            stage,
            reason: e.to_string(),
        }),
        Err(ureq::Error::Status(status, _)) => Err(GitlabError::Status { stage, status }),
        Err(ureq::Error::Transport(t)) => Err(GitlabError::Transport {
            stage,
            reason: transport_reason(&t),
        }),
    }
}

/// A transport failure's reason, built **without** the request URL — so even
/// though auth rides a header (not the URL), the diagnostic stays URL-free.
fn transport_reason(t: &ureq::Transport) -> String {
    match t.message() {
        Some(message) => format!("{}: {message}", t.kind()),
        None => t.kind().to_string(),
    }
}

impl GitlabClient for Gitlab {
    fn current_user(&self) -> Result<User, GitlabError> {
        let stage = "current user";
        // GET /api/v4/user → the authenticated user (id + username).
        let body = self.get(stage, "/user")?;
        parse_user(stage, &body)
    }

    fn list_issues(
        &self,
        project: &Project,
        state: &str,
        labels: &str,
    ) -> Result<Vec<Issue>, GitlabError> {
        let stage = "list issues";
        // GET /api/v4/projects/:id/issues?state=&labels= → issues carrying the
        // source label (a scoped `afkd::ready` survives verbatim as a labels value).
        let req = self
            .agent
            .get(&self.url(&format!("/projects/{}/issues", project.encoded())))
            .set("PRIVATE-TOKEN", &self.token)
            .query("state", state)
            .query("labels", labels);
        let body = body(stage, req.call())?;
        parse_issues(stage, &body)
    }

    fn list_open_mrs(&self, project: &Project) -> Result<Vec<MergeRequest>, GitlabError> {
        let stage = "list merge requests";
        // GET /api/v4/projects/:id/merge_requests?state=opened → the open MRs.
        let req = self
            .agent
            .get(&self.url(&format!("/projects/{}/merge_requests", project.encoded())))
            .set("PRIVATE-TOKEN", &self.token)
            .query("state", "opened");
        let body = body(stage, req.call())?;
        parse_mrs(stage, &body)
    }

    fn get_assignees(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
    ) -> Result<Vec<User>, GitlabError> {
        let stage = "get item";
        // GET /api/v4/projects/:id/{issues|merge_requests}/:iid → the item (the
        // claim re-read reads its assignees).
        let body = self.get(stage, {
            &format!("/projects/{}/{}/{iid}", project.encoded(), kind.path())
        })?;
        parse_assignees(stage, &body)
    }

    fn set_assignees(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        ids: &[u64],
    ) -> Result<(), GitlabError> {
        let stage = "set assignees";
        // PUT …/:iid { assignee_ids } → replace the assignee set (GitLab writes
        // numeric ids, so the re-read compares ids).
        self.put_item(stage, project, kind, iid, &json!({ "assignee_ids": ids }))
    }

    fn add_label(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        name: &str,
    ) -> Result<(), GitlabError> {
        let stage = "add label";
        // PUT …/:iid { add_labels } → add the label by name (no id dance).
        self.put_item(stage, project, kind, iid, &json!({ "add_labels": name }))
    }

    fn remove_label(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        name: &str,
    ) -> Result<(), GitlabError> {
        let stage = "remove label";
        // PUT …/:iid { remove_labels } → remove the single named label (by name —
        // GitLab has no all-clearing label path).
        self.put_item(stage, project, kind, iid, &json!({ "remove_labels": name }))
    }

    fn set_state(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        event: &str,
    ) -> Result<(), GitlabError> {
        let stage = "set state";
        // PUT …/:iid { state_event } → open→closed via `close`.
        self.put_item(stage, project, kind, iid, &json!({ "state_event": event }))
    }

    fn list_mr_notes(&self, project: &Project, iid: u64) -> Result<Vec<Note>, GitlabError> {
        let stage = "list notes";
        // GET /api/v4/projects/:id/merge_requests/:iid/notes → the MR's notes (the
        // review feedback; GitLab has no separate review list).
        let body = self.get(
            stage,
            &format!("/projects/{}/merge_requests/{iid}/notes", project.encoded()),
        )?;
        parse_notes(stage, &body)
    }

    fn post_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        text: &str,
    ) -> Result<(), GitlabError> {
        let stage = "post comment";
        // POST /api/v4/projects/:id/{issues|merge_requests}/:iid/notes { body } →
        // a note (GitLab's comment), routed by `kind` like every other item write.
        let req = self
            .agent
            .post(&self.url(&format!(
                "/projects/{}/{}/{iid}/notes",
                project.encoded(),
                kind.path()
            )))
            .set("PRIVATE-TOKEN", &self.token);
        send_json(stage, req, &json!({ "body": text })).map(|_| ())
    }
}

// --- Pure parsing (no network): JSON shapes + RFC-3339 timestamps. -----------

fn decode(stage: &'static str, body: &str) -> Result<Value, GitlabError> {
    serde_json::from_str(body).map_err(|e| decode_err(stage, &e.to_string()))
}

fn decode_err(stage: &'static str, reason: &str) -> GitlabError {
    GitlabError::Decode {
        stage,
        reason: reason.to_string(),
    }
}

fn as_array<'a>(
    stage: &'static str,
    value: &'a Value,
    what: &str,
) -> Result<&'a Vec<Value>, GitlabError> {
    value
        .as_array()
        .ok_or_else(|| decode_err(stage, &format!("expected an array of {what}")))
}

/// Parse the `GET /user` response into a [`User`].
pub fn parse_user(stage: &'static str, body: &str) -> Result<User, GitlabError> {
    let value = decode(stage, body)?;
    value_to_user(&value).ok_or_else(|| decode_err(stage, "user missing id/username"))
}

/// Parse an issues array into [`Issue`]s.
pub fn parse_issues(stage: &'static str, body: &str) -> Result<Vec<Issue>, GitlabError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "issues")?
        .iter()
        .filter_map(value_to_issue)
        .collect())
}

/// Parse a merge-requests array into [`MergeRequest`]s.
pub(crate) fn parse_mrs(stage: &'static str, body: &str) -> Result<Vec<MergeRequest>, GitlabError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "merge requests")?
        .iter()
        .filter_map(value_to_mr)
        .collect())
}

/// Parse a single item's `assignees` array (the claim re-read).
pub(crate) fn parse_assignees(stage: &'static str, body: &str) -> Result<Vec<User>, GitlabError> {
    let value = decode(stage, body)?;
    Ok(value
        .get("assignees")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_user).collect())
        .unwrap_or_default())
}

/// Parse a notes array into [`Note`]s.
pub(crate) fn parse_notes(stage: &'static str, body: &str) -> Result<Vec<Note>, GitlabError> {
    let value = decode(stage, body)?;
    Ok(as_array(stage, &value, "notes")?
        .iter()
        .filter_map(value_to_note)
        .collect())
}

fn value_to_user(v: &Value) -> Option<User> {
    let id = v.get("id")?.as_u64()?;
    let username = v
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(User { id, username })
}

fn value_to_label_name(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    v.get("name").and_then(Value::as_str).map(str::to_string)
}

fn value_to_labels(v: &Value) -> Vec<String> {
    v.get("labels")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_label_name).collect())
        .unwrap_or_default()
}

fn value_to_assignees(v: &Value) -> Vec<User> {
    v.get("assignees")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_user).collect())
        .unwrap_or_default()
}

fn value_to_issue(v: &Value) -> Option<Issue> {
    let iid = v.get("iid")?.as_u64()?;
    Some(Issue {
        iid,
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        body: v
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        state: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("opened")
            .to_string(),
        labels: value_to_labels(v),
        assignees: value_to_assignees(v),
    })
}

fn value_to_mr(v: &Value) -> Option<MergeRequest> {
    let iid = v.get("iid")?.as_u64()?;
    let author = v.get("author").and_then(value_to_user).unwrap_or(User {
        id: 0,
        username: String::new(),
    });
    Some(MergeRequest {
        iid,
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        body: v
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        source_branch: v
            .get("source_branch")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author,
        state: v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("opened")
            .to_string(),
        labels: value_to_labels(v),
        assignees: value_to_assignees(v),
    })
}

fn value_to_note(v: &Value) -> Option<Note> {
    let id = v.get("id")?.as_u64()?;
    let author = v.get("author").and_then(value_to_user).unwrap_or(User {
        id: 0,
        username: String::new(),
    });
    let updated_at = v
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .unwrap_or(UNIX_EPOCH);
    Some(Note {
        id,
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author,
        updated_at,
    })
}

/// Parse an RFC-3339 / ISO-8601 timestamp into a [`SystemTime`], dependency-free.
///
/// Handles the forms GitLab emits: `2026-06-27T12:34:56Z`, a numeric offset
/// `…+02:00`/`…-05:00`, and fractional seconds `…12:34:56.789Z`. Returns `None`
/// for anything it cannot read, so a malformed timestamp degrades to a default
/// rather than panicking. Only times at or after the Unix epoch are represented.
pub fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    // Split date and time on the `T` (tolerate a space separator too).
    let (date, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut d = date.splitn(3, '-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    // The time runs up to the timezone designator (`Z`, `+`, or `-`). A bare time
    // with no designator is read as UTC.
    let (time, offset_secs) = split_offset(rest)?;
    let mut t = time.splitn(3, ':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let sec_field = t.next().unwrap_or("0");
    // Drop any fractional part — second granularity is all the watermark needs.
    let second: i64 = sec_field.split('.').next()?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_secs;
    if total < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(total as u64))
}

/// Split a time string from its trailing timezone designator, returning the bare
/// `HH:MM:SS[.fff]` and the offset in seconds (positive east of UTC). A `Z` or an
/// absent designator is zero offset.
fn split_offset(time_and_tz: &str) -> Option<(&str, i64)> {
    if let Some(stripped) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        return Some((stripped, 0));
    }
    // Scan from the seconds onward for a `+`/`-` introducing the offset (the
    // date's hyphens are already consumed, so any `-` here is the tz sign).
    for (i, c) in time_and_tz.char_indices() {
        if (c == '+' || c == '-') && i > 0 {
            let (time, tz) = time_and_tz.split_at(i);
            let sign = if c == '+' { 1 } else { -1 };
            let body = &tz[1..];
            let (h, m) = body.split_once(':').unwrap_or((body, "0"));
            let h: i64 = h.parse().ok()?;
            let m: i64 = m.parse().ok()?;
            return Some((time, sign * (h * 3_600 + m * 60)));
        }
    }
    Some((time_and_tz, 0))
}

/// Days since 1970-01-01 for a civil `(year, month, day)` (Howard Hinnant's
/// `days_from_civil`, exact for the proleptic Gregorian calendar).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
pub use mock::{Action, MockClient};

#[cfg(test)]
mod mock {
    //! An in-memory [`GitlabClient`] (test-only). No network: every trigger and
    //! settings test drives this mock; the real [`Gitlab`] HTTP code is exercised
    //! only against the loopback `Stub` below.

    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A recorded mutation against the mock forge, for assertions. Each carries the
    /// [`ItemKind`] so a test can assert issue-vs-MR routing.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Action {
        /// An item's assignees were replaced (by id).
        Assign {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The new assignee ids.
            ids: Vec<u64>,
        },
        /// A label was added to an item.
        Label {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The label name added.
            name: String,
        },
        /// A label was removed from an item (by name — never an all-clearing path).
        Unlabel {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The label name removed.
            name: String,
        },
        /// An item's state event was applied.
        State {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The state event (`close`).
            event: String,
        },
        /// A literal comment (note) was posted on an item.
        Comment {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The comment body posted.
            body: String,
        },
    }

    /// An in-memory forge: tests seed issues/MRs/notes (each with an explicit
    /// timestamp), drive a trigger against it, and inspect the recorded [`Action`]s.
    /// A stage can be made to fail or panic, and a rival assignee id can be injected
    /// on the next `set_assignees` to exercise the lost-race path.
    #[derive(Default)]
    pub struct MockClient {
        me: Mutex<User>,
        issues: Mutex<Vec<Issue>>,
        mrs: Mutex<Vec<MergeRequest>>,
        notes: Mutex<HashMap<u64, Vec<Note>>>,
        actions: Mutex<Vec<Action>>,
        fail_stage: Mutex<Option<&'static str>>,
        panic_stage: Mutex<Option<&'static str>>,
        /// When set, the next `set_assignees` is overwritten by this rival id (the
        /// concurrent-claim race).
        rival_on_set: Mutex<Option<u64>>,
    }

    impl MockClient {
        /// A fresh forge whose authenticated user is `(id, username)`.
        pub fn new(id: u64, username: &str) -> Self {
            let c = Self::default();
            *lock(&c.me) = User {
                id,
                username: username.to_string(),
            };
            c
        }

        /// Seed an issue (open, with the given labels and no assignees).
        pub fn add_issue(&self, iid: u64, title: &str, body: &str, labels: &[&str]) {
            lock(&self.issues).push(Issue {
                iid,
                title: title.to_string(),
                body: body.to_string(),
                state: "opened".to_string(),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                assignees: Vec::new(),
            });
        }

        /// Seed an open MR authored by `(author_id, author_name)`, on `source_branch`.
        pub(crate) fn add_mr(
            &self,
            iid: u64,
            author_id: u64,
            author_name: &str,
            source_branch: &str,
        ) {
            lock(&self.mrs).push(MergeRequest {
                iid,
                title: format!("MR {iid}"),
                body: String::new(),
                source_branch: source_branch.to_string(),
                author: User {
                    id: author_id,
                    username: author_name.to_string(),
                },
                state: "opened".to_string(),
                labels: Vec::new(),
                assignees: Vec::new(),
            });
        }

        /// Seed a note on an MR by `(author_id, author_name)`, updated `secs` after
        /// epoch.
        pub(crate) fn add_note(
            &self,
            iid: u64,
            id: u64,
            author_id: u64,
            author_name: &str,
            secs: u64,
        ) {
            lock(&self.notes).entry(iid).or_default().push(Note {
                id,
                body: format!("note {id}"),
                author: User {
                    id: author_id,
                    username: author_name.to_string(),
                },
                updated_at: UNIX_EPOCH + Duration::from_secs(secs),
            });
        }

        /// Make every call belonging to `stage` fail with a transport error.
        pub fn fail(&self, stage: &'static str) {
            *lock(&self.fail_stage) = Some(stage);
        }

        /// Stop failing.
        pub fn clear_failure(&self) {
            *lock(&self.fail_stage) = None;
        }

        /// Make every call belonging to `stage` panic (the slot-stranding vector).
        pub fn panic_on(&self, stage: &'static str) {
            *lock(&self.panic_stage) = Some(stage);
        }

        /// Arm a concurrent rival: the next `set_assignees` is overwritten by
        /// `rival_id`, so the claim re-read loses the race.
        pub fn rival_claims_next(&self, rival_id: u64) {
            *lock(&self.rival_on_set) = Some(rival_id);
        }

        /// The recorded mutations, in order.
        pub fn actions(&self) -> Vec<Action> {
            lock(&self.actions).clone()
        }

        /// The current assignee ids on an item (for assertions).
        pub fn assignee_ids(&self, kind: ItemKind, iid: u64) -> Vec<u64> {
            self.with_item(kind, iid, |item| item.iter().map(|u| u.id).collect())
                .unwrap_or_default()
        }

        /// Whether item `iid` carries label `name` (for assertions).
        pub fn has_label(&self, kind: ItemKind, iid: u64, name: &str) -> bool {
            match kind {
                ItemKind::Issue => lock(&self.issues)
                    .iter()
                    .find(|i| i.iid == iid)
                    .map(|i| i.labels.iter().any(|l| l == name))
                    .unwrap_or(false),
                ItemKind::MergeRequest => lock(&self.mrs)
                    .iter()
                    .find(|m| m.iid == iid)
                    .map(|m| m.labels.iter().any(|l| l == name))
                    .unwrap_or(false),
            }
        }

        /// Read the assignees of an item via a closure (issue/MR dispatch).
        fn with_item<T>(
            &self,
            kind: ItemKind,
            iid: u64,
            f: impl FnOnce(&[User]) -> T,
        ) -> Option<T> {
            match kind {
                ItemKind::Issue => lock(&self.issues)
                    .iter()
                    .find(|i| i.iid == iid)
                    .map(|i| f(&i.assignees)),
                ItemKind::MergeRequest => lock(&self.mrs)
                    .iter()
                    .find(|m| m.iid == iid)
                    .map(|m| f(&m.assignees)),
            }
        }

        /// Apply a mutation to an item's `(assignees, labels, state)` tuple.
        fn mutate_item(
            &self,
            kind: ItemKind,
            iid: u64,
            f: impl FnOnce(&mut Vec<User>, &mut Vec<String>, &mut String),
        ) {
            match kind {
                ItemKind::Issue => {
                    if let Some(i) = lock(&self.issues).iter_mut().find(|i| i.iid == iid) {
                        f(&mut i.assignees, &mut i.labels, &mut i.state);
                    }
                }
                ItemKind::MergeRequest => {
                    if let Some(m) = lock(&self.mrs).iter_mut().find(|m| m.iid == iid) {
                        f(&mut m.assignees, &mut m.labels, &mut m.state);
                    }
                }
            }
        }

        fn guard(&self, stage: &'static str) -> Result<(), GitlabError> {
            if *lock(&self.panic_stage) == Some(stage) {
                panic!("mock gitlab panic at stage '{stage}'");
            }
            if *lock(&self.fail_stage) == Some(stage) {
                Err(GitlabError::Transport {
                    stage,
                    reason: "mock failure".into(),
                })
            } else {
                Ok(())
            }
        }
    }

    impl GitlabClient for MockClient {
        fn current_user(&self) -> Result<User, GitlabError> {
            self.guard("current user")?;
            Ok(lock(&self.me).clone())
        }

        fn list_issues(
            &self,
            _project: &Project,
            state: &str,
            labels: &str,
        ) -> Result<Vec<Issue>, GitlabError> {
            self.guard("list issues")?;
            Ok(lock(&self.issues)
                .iter()
                .filter(|i| state == "all" || i.state == state)
                .filter(|i| labels.is_empty() || i.has_label(labels))
                .cloned()
                .collect())
        }

        fn list_open_mrs(&self, _project: &Project) -> Result<Vec<MergeRequest>, GitlabError> {
            self.guard("list merge requests")?;
            Ok(lock(&self.mrs).clone())
        }

        fn get_assignees(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
        ) -> Result<Vec<User>, GitlabError> {
            self.guard("get item")?;
            self.with_item(kind, iid, |a| a.to_vec())
                .ok_or(GitlabError::Status {
                    stage: "get item",
                    status: 404,
                })
        }

        fn set_assignees(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            ids: &[u64],
        ) -> Result<(), GitlabError> {
            self.guard("set assignees")?;
            let rival = lock(&self.rival_on_set).take();
            self.mutate_item(kind, iid, |assignees, _labels, _state| {
                *assignees = ids
                    .iter()
                    .map(|id| User {
                        id: *id,
                        username: String::new(),
                    })
                    .collect();
                // A concurrent rival overwrites our write — the lost race the claim
                // re-read must detect.
                if let Some(rival) = rival {
                    *assignees = vec![User {
                        id: rival,
                        username: String::new(),
                    }];
                }
            });
            lock(&self.actions).push(Action::Assign {
                kind,
                iid,
                ids: ids.to_vec(),
            });
            Ok(())
        }

        fn add_label(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            name: &str,
        ) -> Result<(), GitlabError> {
            self.guard("add label")?;
            self.mutate_item(kind, iid, |_assignees, labels, _state| {
                if !labels.iter().any(|l| l == name) {
                    labels.push(name.to_string());
                }
            });
            lock(&self.actions).push(Action::Label {
                kind,
                iid,
                name: name.to_string(),
            });
            Ok(())
        }

        fn remove_label(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            name: &str,
        ) -> Result<(), GitlabError> {
            self.guard("remove label")?;
            self.mutate_item(kind, iid, |_assignees, labels, _state| {
                labels.retain(|l| l != name);
            });
            lock(&self.actions).push(Action::Unlabel {
                kind,
                iid,
                name: name.to_string(),
            });
            Ok(())
        }

        fn set_state(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            event: &str,
        ) -> Result<(), GitlabError> {
            self.guard("set state")?;
            self.mutate_item(kind, iid, |_assignees, _labels, state| {
                if event == "close" {
                    *state = "closed".to_string();
                }
            });
            lock(&self.actions).push(Action::State {
                kind,
                iid,
                event: event.to_string(),
            });
            Ok(())
        }

        fn list_mr_notes(&self, _project: &Project, iid: u64) -> Result<Vec<Note>, GitlabError> {
            self.guard("list notes")?;
            Ok(lock(&self.notes).get(&iid).cloned().unwrap_or_default())
        }

        fn post_comment(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            text: &str,
        ) -> Result<(), GitlabError> {
            self.guard("post comment")?;
            lock(&self.actions).push(Action::Comment {
                kind,
                iid,
                body: text.to_string(),
            });
            Ok(())
        }
    }

    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn project() -> Project {
        Project::new("group/widgets")
    }

    #[test]
    fn set_then_reread_reflects_the_assignee_ids() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.set_assignees(&project(), ItemKind::Issue, 7, &[1])
            .unwrap();
        assert_eq!(c.assignee_ids(ItemKind::Issue, 7), vec![1]);
    }

    #[test]
    fn rival_injection_overwrites_our_set() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.rival_claims_next(99);
        c.set_assignees(&project(), ItemKind::Issue, 7, &[1])
            .unwrap();
        assert_eq!(c.assignee_ids(ItemKind::Issue, 7), vec![99]);
    }

    #[test]
    fn label_add_then_remove_by_name_records_the_kind() {
        let c = MockClient::new(1, "me");
        c.add_mr(3, 1, "me", "feature/x");
        c.add_label(&project(), ItemKind::MergeRequest, 3, "afkd::claimed")
            .unwrap();
        assert!(c.has_label(ItemKind::MergeRequest, 3, "afkd::claimed"));
        c.remove_label(&project(), ItemKind::MergeRequest, 3, "afkd::claimed")
            .unwrap();
        assert!(!c.has_label(ItemKind::MergeRequest, 3, "afkd::claimed"));
        assert!(c.actions().iter().any(|a| matches!(
            a,
            Action::Unlabel { kind: ItemKind::MergeRequest, name, .. } if name == "afkd::claimed"
        )));
    }

    #[test]
    fn failure_injection_is_scoped_to_a_stage() {
        let c = MockClient::new(1, "me");
        c.fail("list issues");
        assert!(c.list_issues(&project(), "opened", "").is_err());
        c.clear_failure();
        assert!(c.list_issues(&project(), "opened", "").is_ok());
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn encode_project_passes_ids_and_encodes_paths() {
        // A numeric id passes through untouched.
        assert_eq!(encode_project("123"), "123");
        // A path-with-namespace percent-encodes the slashes (and only the slashes).
        assert_eq!(encode_project("acme/widgets"), "acme%2Fwidgets");
        assert_eq!(
            encode_project("group/subgroup/widgets"),
            "group%2Fsubgroup%2Fwidgets"
        );
        // A scoped label-ish value keeps unreserved chars; `:` encodes.
        assert_eq!(encode_project("a.b-c_d~e"), "a.b-c_d~e");
    }

    #[test]
    fn gitlab_api_base_defaults_and_trims() {
        assert_eq!(gitlab_api_base(""), "https://gitlab.com/api/v4");
        assert_eq!(
            gitlab_api_base("https://gitlab.example.com"),
            "https://gitlab.example.com/api/v4"
        );
        assert_eq!(
            gitlab_api_base("https://gitlab.example.com/"),
            "https://gitlab.example.com/api/v4"
        );
    }

    #[test]
    fn parse_rfc3339_handles_z_offset_and_fractional() {
        let z = parse_rfc3339("2021-01-01T00:00:00Z").unwrap();
        assert_eq!(z, UNIX_EPOCH + Duration::from_secs(1_609_459_200));
        let off = parse_rfc3339("2021-01-01T02:00:00+02:00").unwrap();
        assert_eq!(off, z);
        let neg = parse_rfc3339("2020-12-31T19:00:00-05:00").unwrap();
        assert_eq!(neg, z);
        let frac = parse_rfc3339("2021-01-01T00:00:00.123456Z").unwrap();
        assert_eq!(frac, z);
        assert!(parse_rfc3339("not a date").is_none());
        assert!(parse_rfc3339("2021-13-01T00:00:00Z").is_none());
    }

    #[test]
    fn parse_rfc3339_rejects_out_of_range_and_pre_epoch_times() {
        // An out-of-range clock field (hour 24) is refused.
        assert!(parse_rfc3339("2021-01-01T24:00:00Z").is_none());
        assert!(parse_rfc3339("2021-01-01T00:60:00Z").is_none());
        // A civil time before the Unix epoch has no representation here.
        assert!(parse_rfc3339("1969-12-31T23:00:00Z").is_none());
        assert!(parse_rfc3339("1970-01-01T00:00:00+01:00").is_none());
    }

    #[test]
    fn parse_rfc3339_reads_a_bare_time_with_no_designator_as_utc() {
        // No `Z`/`+`/`-` designator ⇒ zero offset (read as UTC).
        let bare = parse_rfc3339("2021-01-01T00:00:00").unwrap();
        assert_eq!(bare, UNIX_EPOCH + Duration::from_secs(1_609_459_200));
    }

    #[test]
    fn parse_issues_reads_iid_state_labels_and_assignees() {
        let body = r#"[
            {"iid":4,"title":"Fix","description":"do it","state":"opened",
             "labels":["afkd::ready"],
             "assignees":[{"id":8,"username":"bot"}]}
        ]"#;
        let issues = parse_issues("list issues", body).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].iid, 4);
        assert_eq!(issues[0].title, "Fix");
        assert_eq!(issues[0].body, "do it");
        assert!(issues[0].has_label("afkd::ready"));
        assert_eq!(issues[0].assignees[0].id, 8);
        assert_eq!(issues[0].assignees[0].username, "bot");
    }

    #[test]
    fn parse_issues_reads_labels_given_as_objects() {
        // GitLab returns labels as bare strings *or* as `{ "name": … }` objects
        // (the `with_labels_details` shape). The object form resolves through the
        // `name` field; a label that is neither a string nor a named object is
        // dropped rather than faulting the parse.
        let body = r#"[
            {"iid":4,"title":"Fix","description":"","state":"opened",
             "labels":[{"id":9,"name":"afkd::ready"}, 12],
             "assignees":[]}
        ]"#;
        let issues = parse_issues("list issues", body).unwrap();
        assert_eq!(issues.len(), 1);
        assert!(
            issues[0].has_label("afkd::ready"),
            "the object-form label resolves through its `name`"
        );
    }

    #[test]
    fn parse_mrs_reads_source_branch_and_author() {
        let body = r#"[{"iid":12,"title":"MR","description":"","source_branch":"feature/x",
                        "author":{"id":8,"username":"bot"},"state":"opened"}]"#;
        let mrs = parse_mrs("list merge requests", body).unwrap();
        assert_eq!(mrs.len(), 1);
        assert_eq!(mrs[0].iid, 12);
        assert_eq!(mrs[0].source_branch, "feature/x");
        assert_eq!(mrs[0].author.username, "bot");
    }

    #[test]
    fn parse_assignees_reads_the_item_assignees() {
        let body = r#"{"iid":4,"assignees":[{"id":1,"username":"me"},{"id":2,"username":"you"}]}"#;
        let users = parse_assignees("get item", body).unwrap();
        assert_eq!(users.iter().map(|u| u.id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn parse_notes_read_authors_and_times() {
        let notes = parse_notes(
            "list notes",
            r#"[{"id":1,"body":"hi","author":{"id":9,"username":"human"},"updated_at":"2021-01-01T00:00:00Z"}]"#,
        )
        .unwrap();
        assert_eq!(notes[0].author.username, "human");
        assert_eq!(
            notes[0].updated_at,
            UNIX_EPOCH + Duration::from_secs(1_609_459_200)
        );
    }

    #[test]
    fn decode_failures_are_tagged_with_their_stage() {
        let err = parse_issues("list issues", "not json").unwrap_err();
        assert_eq!(err.stage(), "list issues");
        let err = parse_issues("list issues", r#"{"not":"array"}"#).unwrap_err();
        assert!(matches!(err, GitlabError::Decode { .. }));
    }

    #[test]
    fn gitlab_error_stage_is_reported_for_every_variant() {
        assert_eq!(
            GitlabError::Status {
                stage: "list issues",
                status: 500
            }
            .stage(),
            "list issues"
        );
        assert_eq!(
            GitlabError::Transport {
                stage: "get item",
                reason: "x".into()
            }
            .stage(),
            "get item"
        );
        assert_eq!(
            GitlabError::Decode {
                stage: "set state",
                reason: "y".into()
            }
            .stage(),
            "set state"
        );
    }
}

#[cfg(test)]
mod http_tests {
    //! The real [`Gitlab`] HTTP client's request construction, exercised against a
    //! loopback `Stub` (a local socket — **no external network**). Each test pins
    //! one endpoint's method + path (with the `/api/v4` prefix the client builds)
    //! so every cited path has a test in the one place the paths live.

    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    /// What the stub saw on the wire: method, target (path?query), headers, body.
    struct Captured {
        method: String,
        target: String,
        headers: Vec<String>,
        body: String,
    }

    impl Captured {
        fn path(&self) -> &str {
            self.target.split('?').next().unwrap_or("")
        }
        fn has_query(&self, key: &str, value: &str) -> bool {
            let q = match self.target.split_once('?') {
                Some((_, q)) => q,
                None => return false,
            };
            q.split('&').any(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                k == key && url_decode(v) == value
            })
        }
        fn header(&self, name: &str) -> Option<String> {
            // Match the header name case-insensitively, but return the value with
            // its original case preserved (the token's case matters).
            let want = format!("{}:", name.to_ascii_lowercase());
            self.headers.iter().find_map(|h| {
                if h.to_ascii_lowercase().starts_with(&want) {
                    Some(h[want.len()..].trim().to_string())
                } else {
                    None
                }
            })
        }
    }

    fn url_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'%' if i + 2 < bytes.len() => {
                    let hi = (bytes[i + 1] as char).to_digit(16);
                    let lo = (bytes[i + 2] as char).to_digit(16);
                    if let (Some(hi), Some(lo)) = (hi, lo) {
                        out.push((hi * 16 + lo) as u8);
                        i += 3;
                        continue;
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// A one-shot HTTP/1.1 stub: serves one canned reply to one request and hands
    /// the captured request back, driving the real [`Gitlab`] code over a socket.
    struct Stub {
        base: String,
        handle: Option<JoinHandle<()>>,
        rx: mpsc::Receiver<Captured>,
    }

    impl Stub {
        fn serve(response: impl Into<String>) -> Self {
            let response = response.into();
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let port = listener.local_addr().unwrap().port();
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut start = String::new();
                reader.read_line(&mut start).expect("read start line");
                let mut parts = start.trim_end().split(' ');
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let mut headers = Vec::new();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read header");
                    let trimmed = line.trim_end().to_string();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        content_length = rest.trim().parse().unwrap_or(0);
                    }
                    headers.push(trimmed);
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    reader.read_exact(&mut body).expect("read body");
                }
                stream.write_all(response.as_bytes()).expect("write reply");
                stream.flush().ok();
                tx.send(Captured {
                    method,
                    target,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                })
                .ok();
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                handle: Some(handle),
                rx,
            }
        }

        fn client(&self, token: &str) -> Gitlab {
            Gitlab::new(&self.base, token)
        }

        fn captured(self) -> Captured {
            let captured = self.rx.recv().expect("stub captured a request");
            if let Some(h) = self.handle {
                let _ = h.join();
            }
            captured
        }
    }

    fn ok_json(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        )
    }

    fn project() -> Project {
        Project::new("acme/widgets")
    }

    #[test]
    fn current_user_gets_user_with_private_token_auth() {
        let stub = Stub::serve(ok_json(r#"{"id":8,"username":"bot"}"#));
        let client = stub.client("SECRET");
        let user = client.current_user().unwrap();
        assert_eq!(user.username, "bot");
        assert_eq!(user.id, 8);
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v4/user");
        assert_eq!(req.header("private-token").as_deref(), Some("SECRET"));
    }

    #[test]
    fn list_issues_encodes_the_project_and_sends_state_and_labels() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        // A scoped label survives verbatim as the `labels` query value.
        client
            .list_issues(&project(), "opened", "afkd::ready")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues");
        assert!(req.has_query("state", "opened"));
        assert!(req.has_query("labels", "afkd::ready"));
    }

    #[test]
    fn project_is_encoded_as_id() {
        // A numeric id passes through as `/projects/123/…`.
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client
            .list_issues(&Project::new("123"), "opened", "")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.path(), "/api/v4/projects/123/issues");

        // A nested path-with-namespace percent-encodes every slash.
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client
            .list_issues(&Project::new("g/sub/widgets"), "opened", "")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.path(), "/api/v4/projects/g%2Fsub%2Fwidgets/issues");
    }

    #[test]
    fn list_open_mrs_sends_state_opened() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_open_mrs(&project()).unwrap();
        let req = stub.captured();
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/merge_requests");
        assert!(req.has_query("state", "opened"));
    }

    #[test]
    fn get_assignees_reads_the_issue_item_path() {
        let stub = Stub::serve(ok_json(
            r#"{"iid":5,"assignees":[{"id":1,"username":"me"}]}"#,
        ));
        let client = stub.client("t");
        let users = client
            .get_assignees(&project(), ItemKind::Issue, 5)
            .unwrap();
        assert_eq!(users[0].id, 1);
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues/5");
    }

    #[test]
    fn set_assignees_puts_the_assignee_ids_on_the_mr_path() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client
            .set_assignees(&project(), ItemKind::MergeRequest, 5, &[1])
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PUT");
        // The MR path segment, not the issue one.
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/merge_requests/5"
        );
        assert!(req.body.contains("assignee_ids"));
    }

    #[test]
    fn add_label_puts_add_labels_by_name() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client
            .add_label(&project(), ItemKind::Issue, 5, "afkd::claimed")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PUT");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues/5");
        assert!(req.body.contains("add_labels"));
        assert!(req.body.contains("afkd::claimed"));
    }

    #[test]
    fn remove_label_puts_remove_labels_with_the_exact_scoped_name() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client
            .remove_label(&project(), ItemKind::Issue, 5, "afkd::ready")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PUT");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues/5");
        // A single named label in `remove_labels` — never an all-clearing path.
        assert!(req.body.contains("remove_labels"));
        assert!(req.body.contains("afkd::ready"));
    }

    #[test]
    fn set_state_puts_state_event_close() {
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client
            .set_state(&project(), ItemKind::Issue, 5, "close")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PUT");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues/5");
        assert!(req.body.contains("state_event"));
        assert!(req.body.contains("close"));
    }

    #[test]
    fn list_mr_notes_reads_the_notes_path() {
        let stub = Stub::serve(ok_json("[]"));
        let client = stub.client("t");
        client.list_mr_notes(&project(), 5).unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "GET");
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/merge_requests/5/notes"
        );
    }

    #[test]
    fn post_comment_posts_the_body_on_the_kind_notes_path() {
        // Issue routes to `issues`; MR routes to `merge_requests` — the `kind`
        // selects the segment exactly as every other item write does.
        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client
            .post_comment(&project(), ItemKind::Issue, 5, "handled by afkd")
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues/5/notes");
        assert!(req.body.contains("handled by afkd"));

        let stub = Stub::serve(ok_json("{}"));
        let client = stub.client("t");
        client
            .post_comment(&project(), ItemKind::MergeRequest, 7, "hi")
            .unwrap();
        let req = stub.captured();
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/merge_requests/7/notes"
        );
    }

    /// A reply that promises more body bytes (`Content-Length`) than it sends, then closes
    /// the socket: reading it to a string hits a premature EOF. Drives the `body` decode
    /// arm the ordinary `ok_json` shape (an exact length) never reaches.
    fn truncated_body() -> String {
        // Declare 64 body bytes but send only one, then the stub thread drops the stream
        // (EOF). `into_string()` reads to the promised length, sees the socket close early,
        // and returns an `io::Error` — mapped to `GitlabError::Decode`.
        "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nContent-Type: application/json\r\n\r\n{"
            .to_string()
    }

    #[test]
    fn a_truncated_body_maps_to_a_decode_error() {
        // `body` reads the response text BEFORE any parse, so the premature EOF surfaces as
        // `Decode` tagged with the request's stage — not a `Status`/`Transport`. The gitea
        // and github siblings pin the same arm; GitLab's `body` had no test for it.
        let stub = Stub::serve(truncated_body());
        let client = stub.client("t");
        let err = client.current_user().unwrap_err();
        assert!(
            matches!(
                err,
                GitlabError::Decode {
                    stage: "current user",
                    ..
                }
            ),
            "a truncated body must map to a staged Decode error, got {err:?}"
        );
        let _ = stub.captured();
    }

    #[test]
    fn non_success_status_maps_to_status_error_tagged_with_stage() {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let stub = Stub::serve(resp);
        let client = stub.client("t");
        let err = client
            .get_assignees(&project(), ItemKind::Issue, 9)
            .unwrap_err();
        assert!(matches!(
            err,
            GitlabError::Status {
                stage: "get item",
                status: 404
            }
        ));
        let _ = stub.captured();
    }

    #[test]
    fn transport_error_reason_never_carries_the_token() {
        // A transport failure must not fold the token into the logged error. Point
        // a client (with a recognizable token) at a dead port and assert the secret
        // appears nowhere in the resulting error, Display included.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let token = "SUPERSECRET-PAT-9f3a";
        let client = Gitlab::new(format!("http://127.0.0.1:{port}"), token);
        let err = client.current_user().unwrap_err();
        let GitlabError::Transport { reason, .. } = &err else {
            panic!("expected a transport error, got {err:?}");
        };
        assert!(
            !reason.contains(token),
            "token leaked into reason: {reason}"
        );
        assert!(
            !err.to_string().contains(token),
            "token leaked into Display: {err}"
        );
    }
}
