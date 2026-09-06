//! The mockable GitLab client seam both triggers drive, the plain value types it
//! exchanges, the typed [`GitlabError`], the **real [`Gitlab`] HTTP client** over
//! the `/api/v4` surface, and a `#[cfg(test)]` in-memory `MockClient` for offline
//! tests.
//!
//! All GitLab-specific knowledge lives here — every `/api/v4` endpoint path, every
//! request payload, the `PRIVATE-TOKEN` credential, the project-id encoding, and
//! the JSON shapes — so the version-drift blast radius is **one file** (ADR-0041).
//! Each endpoint carries a citing comment to docs.gitlab.com so a drift fix is a
//! one-place edit. The vendor-blind plumbing underneath — the agent, URL
//! construction, auth-header stamping, send-and-decode, and the RFC-3339 reader —
//! is [`afkd_forge::http`]/[`afkd_forge::rfc3339`], shared with the two sibling
//! forges.
//!
//! GitLab diverges from the Gitea template in the deepest places: identity is an
//! id **and** a username ([`User`]), issues and merge requests live under distinct
//! path segments (an internal [`ItemKind`] threads the choice), assignment writes
//! numeric ids (`assignee_ids`), the whole lifecycle rides one `PUT`, and MR
//! feedback is **notes** — there is no Gitea-style review list. A project id is a
//! numeric id or a URL-encoded path-with-namespace ([`encode_project`]).
//!
//! The seam ([`GitlabClient`]) carries only what the triggers need, **by meaning**;
//! the REST shape stays confined to the [`Gitlab`] adapter. The blocking spine
//! matches afkd's threads/sync runtime (no async); the response *parsing* is
//! split into pure functions tested with no network, and the HTTP layer itself is
//! exercised only against a loopback `Stub` (no external host).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afkd_forge::http::{
    encode_segment, Auth, HttpClient, HttpError, DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT,
};
use serde_json::{json, Value};
use thiserror::Error;

/// The shared RFC-3339 reader, re-exported so a note watermark reads the same
/// instant here as at the two sibling forges.
pub use afkd_forge::rfc3339::parse_rfc3339;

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
/// `/issues/:iid` and `/merge_requests/:iid` paths. [`Hash`] because the mock keys
/// its note threads on `(kind, iid)` — an issue and an MR sharing one iid are two
/// distinct threads on the forge, and must be here too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

/// A merge-request **note** (comment), with its author and its two times. GitLab
/// has no Gitea-style review list, so notes are the only MR feedback the seam reads.
///
/// The two times are **not** interchangeable, and each has one reader: `created_at`
/// is when the note was written, the order a claim marker reads (an edit cannot
/// reshuffle who spoke first); `updated_at` is the one the watermark compares (an
/// edit *is* something new to answer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The note's stable id.
    pub id: u64,
    /// The note body.
    pub body: String,
    /// The note author.
    pub author: User,
    /// When the note was created, as the forge reports it (RFC-3339).
    pub created_at: SystemTime,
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

/// The failure vocabulary the shared HTTP spine reports through: the three staged
/// variants above, so the plumbing builds a [`GitlabError`] without naming GitLab.
impl HttpError for GitlabError {
    fn status(stage: &'static str, status: u16) -> Self {
        GitlabError::Status { stage, status }
    }
    fn transport(stage: &'static str, reason: String) -> Self {
        GitlabError::Transport { stage, reason }
    }
    fn decode(stage: &'static str, reason: &str) -> Self {
        GitlabError::Decode {
            stage,
            reason: reason.to_string(),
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

    /// List an item's notes — `GET /projects/:id/{issues|merge_requests}/:iid/notes`.
    /// The MR-review trigger reads them as review feedback; the claim re-reads them
    /// to decide who holds the item, so both of GitLab's paths are routed by `kind`.
    fn list_notes(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
    ) -> Result<Vec<Note>, GitlabError>;

    /// Post a literal comment (note) on an item, returning the created note (its id
    /// and creation time, which a claim marker needs to recognise and order its own
    /// word) — `POST /projects/:id/{issues|merge_requests}/:iid/notes { body }`.
    fn post_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        text: &str,
    ) -> Result<Note, GitlabError>;

    /// Delete one note by id (releasing a claim marker) —
    /// `DELETE /projects/:id/{issues|merge_requests}/:iid/notes/:note_id`. GitLab
    /// scopes the path to the **item**, so the `kind`/`iid` ride along.
    fn delete_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        note_id: u64,
    ) -> Result<(), GitlabError>;

    /// Rewrite one note's body by id (renewing a claim marker) —
    /// `PUT /projects/:id/{issues|merge_requests}/:iid/notes/:note_id { body }`.
    /// Item-scoped like the delete it sits beside, and it moves the note's
    /// `updated_at` — which is what a rival's claim decision reads as liveness.
    fn edit_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        note_id: u64,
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
    fn list_notes(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
    ) -> Result<Vec<Note>, GitlabError> {
        (**self).list_notes(project, kind, iid)
    }
    fn post_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        text: &str,
    ) -> Result<Note, GitlabError> {
        (**self).post_comment(project, kind, iid, text)
    }
    fn delete_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        note_id: u64,
    ) -> Result<(), GitlabError> {
        (**self).delete_comment(project, kind, iid, note_id)
    }
    fn edit_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        note_id: u64,
        text: &str,
    ) -> Result<(), GitlabError> {
        (**self).edit_comment(project, kind, iid, note_id, text)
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
    encode_segment(project)
}

/// The `/projects/:id/{issues|merge_requests}/:iid` path for an item — the shape
/// the claim re-read, every lifecycle write and the note post all hang off.
fn item_path(project: &Project, kind: ItemKind, iid: u64) -> String {
    format!("/projects/{}/{}/{iid}", project.encoded(), kind.path())
}

/// A [`GitlabClient`] backed by the GitLab `/api/v4` REST API.
pub struct Gitlab {
    http: HttpClient<GitlabError>,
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
        Self {
            http: HttpClient::new(
                // The `/api/v4` root is resolved here, once; the shared spine
                // neither trims nor suffixes what it is handed.
                gitlab_api_base(base_url.as_ref()),
                // Auth rides a header (never a URL query), so the token cannot
                // leak through a transport-error URL.
                Auth::header("PRIVATE-TOKEN", token.into()),
                connect,
                read,
            ),
        }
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
        let req = self.http.request("PUT", &item_path(project, kind, iid));
        self.http.send_json(stage, req, payload).map(|_| ())
    }
}

impl GitlabClient for Gitlab {
    fn current_user(&self) -> Result<User, GitlabError> {
        let stage = "current user";
        // GET /api/v4/user → the authenticated user (id + username).
        let body = self.http.get(stage, "/user")?;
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
            .http
            .request("GET", &format!("/projects/{}/issues", project.encoded()))
            .query("state", state)
            .query("labels", labels);
        let body = self.http.send(stage, req)?;
        parse_issues(stage, &body)
    }

    fn list_open_mrs(&self, project: &Project) -> Result<Vec<MergeRequest>, GitlabError> {
        let stage = "list merge requests";
        // GET /api/v4/projects/:id/merge_requests?state=opened → the open MRs.
        let req = self
            .http
            .request(
                "GET",
                &format!("/projects/{}/merge_requests", project.encoded()),
            )
            .query("state", "opened");
        let body = self.http.send(stage, req)?;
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
        let body = self.http.get(stage, &item_path(project, kind, iid))?;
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

    fn list_notes(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
    ) -> Result<Vec<Note>, GitlabError> {
        let stage = "list notes";
        // GET /api/v4/projects/:id/{issues|merge_requests}/:iid/notes → the item's
        // notes (an MR's review feedback — GitLab has no separate review list — and
        // the claim's re-read). Off the same `item_path` the note post and delete
        // build from, so the kind routing cannot drift.
        let body = self
            .http
            .get(stage, &format!("{}/notes", item_path(project, kind, iid)))?;
        parse_notes(stage, &body)
    }

    fn post_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        text: &str,
    ) -> Result<Note, GitlabError> {
        let stage = "post comment";
        // POST /api/v4/projects/:id/{issues|merge_requests}/:iid/notes { body } →
        // a note (GitLab's comment), routed by `kind` like every other item write.
        // GitLab answers with the created note; it is decoded rather than
        // discarded, so a claim marker can recognise and order its own word.
        let req = self
            .http
            .request("POST", &format!("{}/notes", item_path(project, kind, iid)));
        let body = self.http.send_json(stage, req, &json!({ "body": text }))?;
        parse_note(stage, &body)
    }

    fn delete_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        note_id: u64,
    ) -> Result<(), GitlabError> {
        let stage = "delete comment";
        // DELETE /api/v4/projects/:id/{issues|merge_requests}/:iid/notes/:note_id →
        // drop ONE note, off the same `item_path` every other item write uses so
        // the kind routing cannot drift (ADR-0041).
        let req = self.http.request(
            "DELETE",
            &format!("{}/notes/{note_id}", item_path(project, kind, iid)),
        );
        self.http.send(stage, req).map(|_| ())
    }

    fn edit_comment(
        &self,
        project: &Project,
        kind: ItemKind,
        iid: u64,
        note_id: u64,
        text: &str,
    ) -> Result<(), GitlabError> {
        let stage = "edit comment";
        // PUT /api/v4/projects/:id/{issues|merge_requests}/:iid/notes/:note_id
        // { body } → rewrite ONE note, off the same `item_path` the delete beside it
        // builds from so the kind routing cannot drift (ADR-0041).
        let req = self.http.request(
            "PUT",
            &format!("{}/notes/{note_id}", item_path(project, kind, iid)),
        );
        self.http
            .send_json(stage, req, &json!({ "body": text }))
            .map(|_| ())
    }
}

// --- Pure parsing (no network): the GitLab JSON shapes. ----------------------
// The JSON extraction and the RFC-3339 reader are `afkd_forge`'s; what is GitLab's
// is which field each value type reads (`iid`, `description`, id+username).

/// Parse the `GET /user` response into a [`User`].
pub fn parse_user(stage: &'static str, body: &str) -> Result<User, GitlabError> {
    let value = GitlabError::decode_json(stage, body)?;
    value_to_user(&value).ok_or_else(|| GitlabError::decode(stage, "user missing id/username"))
}

/// Parse an issues array into [`Issue`]s.
pub fn parse_issues(stage: &'static str, body: &str) -> Result<Vec<Issue>, GitlabError> {
    let value = GitlabError::decode_json(stage, body)?;
    Ok(GitlabError::as_array(stage, &value, "issues")?
        .iter()
        .filter_map(value_to_issue)
        .collect())
}

/// Parse a merge-requests array into [`MergeRequest`]s.
pub(crate) fn parse_mrs(stage: &'static str, body: &str) -> Result<Vec<MergeRequest>, GitlabError> {
    let value = GitlabError::decode_json(stage, body)?;
    Ok(GitlabError::as_array(stage, &value, "merge requests")?
        .iter()
        .filter_map(value_to_mr)
        .collect())
}

/// Parse a single item's `assignees` array (the claim re-read).
pub(crate) fn parse_assignees(stage: &'static str, body: &str) -> Result<Vec<User>, GitlabError> {
    let value = GitlabError::decode_json(stage, body)?;
    Ok(value
        .get("assignees")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(value_to_user).collect())
        .unwrap_or_default())
}

/// Parse a notes array into [`Note`]s.
pub(crate) fn parse_notes(stage: &'static str, body: &str) -> Result<Vec<Note>, GitlabError> {
    let value = GitlabError::decode_json(stage, body)?;
    Ok(GitlabError::as_array(stage, &value, "notes")?
        .iter()
        .filter_map(value_to_note)
        .collect())
}

/// Parse a single-note response (the reply to a note POST) into a [`Note`]. Strict:
/// a reply that is not a note object is a decode failure rather than a synthesized
/// value, so a claim can never be built on a fabricated id. Shares `value_to_note`
/// with [`parse_notes`], so the POST reply and the list reply cannot read a note
/// differently.
pub(crate) fn parse_note(stage: &'static str, body: &str) -> Result<Note, GitlabError> {
    let value = GitlabError::decode_json(stage, body)?;
    value_to_note(&value).ok_or_else(|| GitlabError::decode(stage, "note missing id"))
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
    // Both instants read through the same RFC-3339 reader, and both degrade to the
    // epoch when absent — an absent field stays distinguishable from a present one
    // rather than being masked by its sibling's value.
    let created_at = v
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .unwrap_or(UNIX_EPOCH);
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
        created_at,
        updated_at,
    })
}

#[cfg(test)]
pub use mock::{Action, MockClient};

#[cfg(test)]
mod mock {
    //! An in-memory [`GitlabClient`] (test-only). No network: every trigger and
    //! settings test drives this mock; the real [`Gitlab`] HTTP code is exercised
    //! only against the loopback `Stub` below.

    use super::*;
    use crate::common::lock;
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
        /// A note was deleted from an item (by id).
        DeleteComment {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The note id removed.
            id: u64,
        },
        /// A note's body was rewritten (by id) — a claim marker's renewal.
        EditComment {
            /// Which resource.
            kind: ItemKind,
            /// The item's iid.
            iid: u64,
            /// The note id edited.
            id: u64,
            /// The body it now carries.
            body: String,
        },
    }

    /// An in-memory forge: tests seed issues/MRs/notes (each with an explicit
    /// timestamp), drive a trigger against it, and inspect the recorded [`Action`]s.
    /// A stage can be made to fail or panic, the second a posted note is stamped with
    /// can be frozen ([`MockClient::set_clock`], which is what makes a *same-second*
    /// claim race expressible), and a rival claim marker can be injected into the
    /// next note read to exercise the lost-race path.
    #[derive(Default)]
    pub struct MockClient {
        me: Mutex<User>,
        issues: Mutex<Vec<Issue>>,
        mrs: Mutex<Vec<MergeRequest>>,
        /// Note threads, keyed by `(kind, iid)`: an issue #7 and an MR #7 are two
        /// distinct threads on the forge, so they must not share one here.
        notes: Mutex<HashMap<(ItemKind, u64), Vec<Note>>>,
        actions: Mutex<Vec<Action>>,
        fail_stage: Mutex<Option<&'static str>>,
        panic_stage: Mutex<Option<&'static str>>,
        /// How many notes have been posted through `post_comment`, so each returned
        /// note gets a distinct id and a strictly newer timestamp than any seeded
        /// one.
        posted: Mutex<u64>,
        /// When set, every posted note is stamped this many seconds after the epoch
        /// instead of the minted per-post one — so two posts land in the *same
        /// second* with distinct, increasing ids and the claim's tie-break is the
        /// only thing that can decide.
        post_clock: Mutex<Option<u64>>,
        /// When set, the next `list_notes` first drops this rival claim marker into
        /// the thread: a marker that landed between our post and our re-read, with
        /// the test choosing its side of the `(created_at, id)` order.
        rival_on_read: Mutex<Option<Note>>,
    }

    /// The id/timestamp base a `post_comment` mints from: far above the small ids and
    /// epoch-relative seconds tests seed, so a posted note is always the newest.
    const POSTED_ID_BASE: u64 = 1_000_000;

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
            self.add_issue_assigned(iid, title, body, labels, &[]);
        }

        /// Seed an open issue with the given labels **and** assignees (`(id,
        /// username)` each). Unlike driving `set_assignees`, this records no
        /// `Action`, so it seeds a starting state without polluting the
        /// recorded-mutation assertions.
        pub(crate) fn add_issue_assigned(
            &self,
            iid: u64,
            title: &str,
            body: &str,
            labels: &[&str],
            assignees: &[(u64, &str)],
        ) {
            lock(&self.issues).push(Issue {
                iid,
                title: title.to_string(),
                body: body.to_string(),
                state: "opened".to_string(),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                assignees: assignees
                    .iter()
                    .map(|(id, username)| User {
                        id: *id,
                        username: (*username).to_string(),
                    })
                    .collect(),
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

        /// Seed a note on item `(kind, iid)` by `(author_id, author_name)`, updated
        /// `secs` after epoch, with a synthesized `note {id}` body.
        pub(crate) fn add_note(
            &self,
            kind: ItemKind,
            iid: u64,
            id: u64,
            author_id: u64,
            author_name: &str,
            secs: u64,
        ) {
            self.add_note_body(
                kind,
                iid,
                id,
                author_id,
                author_name,
                &format!("note {id}"),
                secs,
            );
        }

        /// Seed a note with an explicit body — what the brief actually renders, and
        /// what seeds a stale or crashed claim marker.
        // A seeding helper: every field is one column of the note it writes, and the
        // `(kind, iid)` head is GitLab's item coordinate.
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn add_note_body(
            &self,
            kind: ItemKind,
            iid: u64,
            id: u64,
            author_id: u64,
            author_name: &str,
            body: &str,
            secs: u64,
        ) {
            // A seeded note is unedited: written when it was last touched.
            self.add_note_edited(kind, iid, id, author_id, author_name, body, secs, secs);
        }

        /// Seed a note written at `created` and last edited at `updated` — the shape
        /// that tells the claim's order key (creation) apart from the MR watermark's
        /// (the edit).
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn add_note_edited(
            &self,
            kind: ItemKind,
            iid: u64,
            id: u64,
            author_id: u64,
            author_name: &str,
            body: &str,
            created: u64,
            updated: u64,
        ) {
            lock(&self.notes)
                .entry((kind, iid))
                .or_default()
                .push(Note {
                    id,
                    body: body.to_string(),
                    author: User {
                        id: author_id,
                        username: author_name.to_string(),
                    },
                    created_at: UNIX_EPOCH + Duration::from_secs(created),
                    updated_at: UNIX_EPOCH + Duration::from_secs(updated),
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

        /// Freeze the second every subsequent `post_comment` is stamped with, leaving
        /// the id counter alone. Two claims posted under one frozen clock therefore
        /// carry **equal** `created_at` and distinct, increasing ids — the
        /// same-second race, where the id tie-break is the only thing that can decide
        /// the winner. Unset (the default) keeps the minted, strictly-increasing
        /// stamp.
        pub(crate) fn set_clock(&self, secs: u64) {
            *lock(&self.post_clock) = Some(secs);
        }

        /// Arm a concurrent rival: the next `list_notes` finds a rival `[afkd-claim]`
        /// marker in the thread — one that landed between our post and our re-read —
        /// authored by `(owner_id, owner)` and owned by `owner`, with note id `id`
        /// and created `secs` after the epoch. The test picks `id`/`secs` to place
        /// the rival either side of our marker in the `(created_at, id)` order.
        pub(crate) fn rival_claims_next(&self, owner_id: u64, owner: &str, id: u64, secs: u64) {
            *lock(&self.rival_on_read) = Some(Note {
                id,
                body: afkd_forge::claim::claim_text(owner),
                author: User {
                    id: owner_id,
                    username: owner.to_string(),
                },
                created_at: UNIX_EPOCH + Duration::from_secs(secs),
                updated_at: UNIX_EPOCH + Duration::from_secs(secs),
            });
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
            self.mutate_item(kind, iid, |assignees, _labels, _state| {
                *assignees = ids
                    .iter()
                    .map(|id| User {
                        id: *id,
                        username: String::new(),
                    })
                    .collect();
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

        fn list_notes(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
        ) -> Result<Vec<Note>, GitlabError> {
            self.guard("list notes")?;
            // An armed rival's marker lands in the thread just before this read —
            // the concurrent claim that was posted while we were settling. It joins
            // the thread for good, as a real one would.
            if let Some(rival) = lock(&self.rival_on_read).take() {
                lock(&self.notes)
                    .entry((kind, iid))
                    .or_default()
                    .push(rival);
            }
            Ok(lock(&self.notes)
                .get(&(kind, iid))
                .cloned()
                .unwrap_or_default())
        }

        fn post_comment(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            text: &str,
        ) -> Result<Note, GitlabError> {
            self.guard("post comment")?;
            // A posted note joins the item's thread, authored by the authenticated
            // user and newest — as the forge does. A later read must see it, or the
            // claim could never find the marker it just wrote.
            let me = lock(&self.me).clone();
            let n = {
                let mut posted = lock(&self.posted);
                *posted += 1;
                *posted
            };
            // The stamp is the frozen clock when one is set (so successive posts tie
            // in the same second), else the minted, strictly-increasing one.
            let at = UNIX_EPOCH
                + Duration::from_secs(lock(&self.post_clock).unwrap_or(POSTED_ID_BASE + n));
            let posted = Note {
                id: POSTED_ID_BASE + n,
                body: text.to_string(),
                author: me,
                created_at: at,
                updated_at: at,
            };
            lock(&self.notes)
                .entry((kind, iid))
                .or_default()
                .push(posted.clone());
            lock(&self.actions).push(Action::Comment {
                kind,
                iid,
                body: text.to_string(),
            });
            Ok(posted)
        }

        fn delete_comment(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            note_id: u64,
        ) -> Result<(), GitlabError> {
            self.guard("delete comment")?;
            if let Some(thread) = lock(&self.notes).get_mut(&(kind, iid)) {
                thread.retain(|n| n.id != note_id);
            }
            lock(&self.actions).push(Action::DeleteComment {
                kind,
                iid,
                id: note_id,
            });
            Ok(())
        }

        fn edit_comment(
            &self,
            _project: &Project,
            kind: ItemKind,
            iid: u64,
            note_id: u64,
            text: &str,
        ) -> Result<(), GitlabError> {
            self.guard("edit comment")?;
            // The forge rewrites the body and moves `updated_at` — the half a rival's
            // claim decision reads as liveness — leaving `created_at` (the order half)
            // exactly where it was.
            let edited_at =
                UNIX_EPOCH + Duration::from_secs(lock(&self.post_clock).unwrap_or(POSTED_ID_BASE));
            if let Some(thread) = lock(&self.notes).get_mut(&(kind, iid)) {
                for note in thread.iter_mut().filter(|n| n.id == note_id) {
                    note.body = text.to_string();
                    note.updated_at = edited_at;
                }
            }
            lock(&self.actions).push(Action::EditComment {
                kind,
                iid,
                id: note_id,
                body: text.to_string(),
            });
            Ok(())
        }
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

    /// An armed rival's marker joins the thread on the **next read**, not on a
    /// write: that is where a concurrent claim becomes visible to us, and it stays
    /// there afterwards (a real rival's marker does not evaporate).
    #[test]
    fn rival_injection_lands_in_the_next_note_read() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.rival_claims_next(99, "rival", 42, 100);

        let first = c.list_notes(&project(), ItemKind::Issue, 7).unwrap();
        assert_eq!(
            first
                .iter()
                .map(|n| (n.id, n.body.clone()))
                .collect::<Vec<_>>(),
            vec![(42, "[afkd-claim] owner=rival".to_string())]
        );
        // Armed once; the marker persists, but no second rival appears.
        assert_eq!(
            c.list_notes(&project(), ItemKind::Issue, 7).unwrap().len(),
            1
        );
        // And it is scoped to the item read: MR #7 is a different thread.
        assert!(c
            .list_notes(&project(), ItemKind::MergeRequest, 7)
            .unwrap()
            .is_empty());
    }

    /// The same-second race is only expressible because the frozen post clock stamps
    /// every posted note alike while the ids keep climbing — exactly the shape
    /// `won_claim`'s `(created_at, id)` tie-break exists for.
    #[test]
    fn a_frozen_post_clock_ties_the_second_but_not_the_ids() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &[]);
        c.set_clock(1_700_000_000);

        let a = c
            .post_comment(&project(), ItemKind::Issue, 7, "[afkd-claim] owner=a")
            .unwrap();
        let b = c
            .post_comment(&project(), ItemKind::Issue, 7, "[afkd-claim] owner=b")
            .unwrap();

        assert_eq!(a.created_at, b.created_at, "one frozen second");
        assert!(a.id < b.id, "distinct, increasing ids: {} {}", a.id, b.id);
        // Both joined the thread, in post order.
        assert_eq!(
            c.list_notes(&project(), ItemKind::Issue, 7)
                .unwrap()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![a.id, b.id]
        );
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

    /// The claim-marker round trip through the mock: the posted note comes back
    /// identified (a minted id above every seeded one, and a creation time) **and**
    /// joins the item's thread — the claim's re-read has to find the marker it just
    /// wrote — and deleting a note by id takes it back out, with the `kind`
    /// recorded, as every other mutation is.
    #[test]
    fn post_then_delete_comment_round_trips_by_id() {
        let c = MockClient::new(7, "björn-öst[bot]");
        c.add_note(ItemKind::MergeRequest, 3, 42, 99, "robertreviewer", 100);
        let posted = c
            .post_comment(
                &project(),
                ItemKind::MergeRequest,
                3,
                "[afkd-claim] owner=björn-öst[bot]\nheld until 12:00",
            )
            .unwrap();

        assert!(
            posted.id > 42,
            "a posted id must outrank every seeded one, got {}",
            posted.id
        );
        assert_eq!(posted.author.username, "björn-öst[bot]");
        assert_eq!(posted.created_at, posted.updated_at);
        assert!(posted.created_at > UNIX_EPOCH + Duration::from_secs(100));
        assert_eq!(
            c.list_notes(&project(), ItemKind::MergeRequest, 3)
                .unwrap()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![42, posted.id],
            "the posted note joined the thread the claim re-reads"
        );
        // It joined *that item's* thread: issue #3 is a separate one.
        assert!(c
            .list_notes(&project(), ItemKind::Issue, 3)
            .unwrap()
            .is_empty());

        c.delete_comment(&project(), ItemKind::MergeRequest, 3, posted.id)
            .unwrap();
        assert_eq!(
            c.list_notes(&project(), ItemKind::MergeRequest, 3)
                .unwrap()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![42],
            "the deleted note left the thread"
        );
        assert!(c.actions().contains(&Action::DeleteComment {
            kind: ItemKind::MergeRequest,
            iid: 3,
            id: posted.id,
        }));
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

    /// The three shapes a real thread mixes: a fresh note, an **edited** one whose
    /// `created_at` is two hours before its `updated_at`, and one the forge sent
    /// without a `created_at` at all. The two times are distinct fields, read
    /// through the same RFC-3339 reader (so GitLab's fractional-second stamps land
    /// where a bare `Z` one would), and a missing one degrades to the epoch rather
    /// than borrowing its sibling's value.
    #[test]
    fn parse_notes_read_authors_and_times() {
        let notes = parse_notes(
            "list notes",
            r#"[
                {"id":1,"body":"hi","author":{"id":9,"username":"human"},
                 "created_at":"2021-01-01T00:00:00.000Z","updated_at":"2021-01-01T00:00:00.000Z"},
                {"id":2,"body":"The token expires mid-retry — see §4 🙏","author":{"id":10,"username":"björn-öst"},
                 "created_at":"2021-01-01T00:00:00.123Z","updated_at":"2021-01-01T02:00:00.456Z"},
                {"id":3,"body":"no creation stamp","author":{"id":9,"username":"human"},
                 "updated_at":"2021-01-01T00:00:00Z"}
            ]"#,
        )
        .unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_609_459_200);
        assert_eq!(notes[0].author.username, "human");
        assert_eq!(notes[0].created_at, t0);
        assert_eq!(notes[0].updated_at, t0);

        // Edited: written at 00:00Z, touched two hours later.
        assert_eq!(notes[1].author.username, "björn-öst");
        assert_eq!(notes[1].created_at, t0);
        assert_eq!(notes[1].updated_at, t0 + Duration::from_secs(7_200));
        assert!(
            notes[1].created_at < notes[1].updated_at,
            "an edited note was created before it was updated"
        );

        // Absent `created_at` degrades to the epoch — distinguishable from a stamp
        // equal to `updated_at`, which is what a fallback to the sibling would give.
        assert_eq!(notes[2].created_at, UNIX_EPOCH);
        assert_eq!(notes[2].updated_at, t0);
    }

    /// The POST reply decodes through the very same `value_to_note` the list reply
    /// does, and is **strict**: a reply carrying no `id` is a staged decode error,
    /// never a synthesized note a claim could be built on.
    #[test]
    fn parse_note_reads_the_posted_note_or_fails_loudly() {
        let posted = parse_note(
            "post comment",
            r#"{"id":90210,"body":"[afkd-claim] owner=björn-öst[bot]\nheld until 12:00",
                "author":{"id":7,"username":"björn-öst[bot]"},
                "created_at":"2026-07-20T09:00:00.512Z","updated_at":"2026-07-20T09:00:00.512Z"}"#,
        )
        .unwrap();
        assert_eq!(posted.id, 90210);
        assert_eq!(posted.author.username, "björn-öst[bot]");
        assert_eq!(
            posted.body,
            "[afkd-claim] owner=björn-öst[bot]\nheld until 12:00"
        );
        assert_eq!(posted.created_at, posted.updated_at);

        let err = parse_note("post comment", r#"{"message":"403 Forbidden"}"#).unwrap_err();
        assert!(
            matches!(
                err,
                GitlabError::Decode {
                    stage: "post comment",
                    ..
                }
            ),
            "a reply with no id must be a staged decode error, got {err:?}"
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

    /// The `201 Created` + created resource a note POST really answers with.
    fn created_json(body: &str) -> String {
        format!(
            "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// The `204 No Content` a note DELETE really answers with.
    fn no_content() -> &'static str {
        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"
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

    /// The notes list is `kind`-routed like every other item call: the MR-review
    /// trigger reads the `merge_requests` thread, the issue claim's re-read the
    /// `issues` one. A single hard-coded path would silently read the wrong thread
    /// for one of them.
    #[test]
    fn list_notes_reads_the_notes_path_of_each_kind() {
        for (kind, path) in [
            (
                ItemKind::MergeRequest,
                "/api/v4/projects/acme%2Fwidgets/merge_requests/5/notes",
            ),
            (
                ItemKind::Issue,
                "/api/v4/projects/acme%2Fwidgets/issues/5/notes",
            ),
        ] {
            let stub = Stub::serve(ok_json("[]"));
            let client = stub.client("t");
            client.list_notes(&project(), kind, 5).unwrap();
            let req = stub.captured();
            assert_eq!(req.method, "GET");
            assert_eq!(req.path(), path, "{kind:?}");
        }
    }

    /// The wire contract *and* the read-back. Issue routes to `issues`; MR routes to
    /// `merge_requests` — the `kind` selects the segment exactly as every other item
    /// write does — and GitLab's `201` + created-note reply is decoded into the id
    /// and creation time a claim marker needs. The issue leg carries a multi-line,
    /// non-ASCII claim body and the fractional-second stamps GitLab emits.
    #[test]
    fn post_comment_posts_the_body_on_the_kind_notes_path() {
        let stub = Stub::serve(created_json(
            r#"{"id":90210,"body":"[afkd-claim] owner=björn-öst[bot]\nheld until 12:00",
                "author":{"id":7,"username":"björn-öst[bot]"},
                "created_at":"2026-07-20T09:00:00.512Z","updated_at":"2026-07-20T09:00:00.512Z"}"#,
        ));
        let client = stub.client("t");
        let posted = client
            .post_comment(
                &project(),
                ItemKind::Issue,
                5,
                "[afkd-claim] owner=björn-öst[bot]\nheld until 12:00",
            )
            .unwrap();
        assert_eq!(posted.id, 90210);
        assert_eq!(posted.author.username, "björn-öst[bot]");
        assert_eq!(
            posted.body,
            "[afkd-claim] owner=björn-öst[bot]\nheld until 12:00"
        );
        // The fractional part truncates to the second; both stamps read the same.
        assert_eq!(
            posted.created_at,
            UNIX_EPOCH + Duration::from_secs(1_784_538_000)
        );
        assert_eq!(posted.created_at, posted.updated_at);

        let req = stub.captured();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/api/v4/projects/acme%2Fwidgets/issues/5/notes");
        assert!(req.body.contains("afkd-claim"));
        assert!(req.body.contains("björn-öst[bot]"));

        let stub = Stub::serve(created_json(
            r#"{"id":90211,"body":"hi","author":{"id":7,"username":"bot"},
                "created_at":"2026-07-20T09:00:00Z","updated_at":"2026-07-20T09:00:00Z"}"#,
        ));
        let client = stub.client("t");
        let posted = client
            .post_comment(&project(), ItemKind::MergeRequest, 7, "hi")
            .unwrap();
        assert_eq!(posted.id, 90211);
        let req = stub.captured();
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/merge_requests/7/notes"
        );
    }

    /// A reply that is not a note object (no `id`) is a staged decode error, not a
    /// silently-successful post: a claim built on a fabricated id is worse than a
    /// loud failure.
    #[test]
    fn post_comment_rejects_a_reply_that_is_not_a_note() {
        let stub = Stub::serve(ok_json(r#"{"message":"403 Forbidden"}"#));
        let client = stub.client("t");
        let err = client
            .post_comment(&project(), ItemKind::Issue, 5, "hi")
            .unwrap_err();
        assert!(
            matches!(
                err,
                GitlabError::Decode {
                    stage: "post comment",
                    ..
                }
            ),
            "an id-less POST reply must map to a staged Decode error, got {err:?}"
        );
        let _ = stub.captured();
    }

    /// The delete path is **item**-scoped, hanging off the same `item_path` the POST
    /// does — so the `kind` routes the deletion exactly as it routes the post.
    #[test]
    fn delete_comment_deletes_the_kind_note_path() {
        let stub = Stub::serve(no_content());
        let client = stub.client("t");
        client
            .delete_comment(&project(), ItemKind::Issue, 5, 90210)
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "DELETE");
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/issues/5/notes/90210"
        );

        let stub = Stub::serve(no_content());
        let client = stub.client("t");
        client
            .delete_comment(&project(), ItemKind::MergeRequest, 7, 90210)
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "DELETE");
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/merge_requests/7/notes/90210"
        );
    }

    /// The renewal's wire contract: a PUT on the **same** item-scoped note path the
    /// DELETE uses, carrying the renewed body — both `ItemKind`s, so the kind routing
    /// cannot drift.
    #[test]
    fn edit_comment_puts_the_kind_note_path() {
        let stub = Stub::serve(ok_json(r#"{"id":90210,"body":"x"}"#));
        let client = stub.client("t");
        client
            .edit_comment(
                &project(),
                ItemKind::Issue,
                5,
                90210,
                "[afkd-claim] owner=björn-öst[bot] renewal=7",
            )
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PUT");
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/issues/5/notes/90210"
        );
        assert!(req.body.contains("afkd-claim"), "{}", req.body);
        assert!(req.body.contains("renewal=7"), "{}", req.body);
        assert!(req.body.contains("björn-öst[bot]"), "{}", req.body);

        let stub = Stub::serve(ok_json(r#"{"id":90210,"body":"x"}"#));
        let client = stub.client("t");
        client
            .edit_comment(
                &project(),
                ItemKind::MergeRequest,
                7,
                90210,
                "[afkd-claim] owner=me renewal=1",
            )
            .unwrap();
        let req = stub.captured();
        assert_eq!(req.method, "PUT");
        assert_eq!(
            req.path(),
            "/api/v4/projects/acme%2Fwidgets/merge_requests/7/notes/90210"
        );
    }

    /// A reply that promises more body bytes (`Content-Length`) than it sends, then closes
    /// the socket: reading it to a string hits a premature EOF. Drives the `body` decode
    /// arm the ordinary `ok_json` shape (an exact length) never reaches.
    fn truncated_body() -> String {
        // Declare 64 body bytes but send only one, then the stub thread drops the stream
        // (EOF). `read_to_string()` reads to the promised length, sees the socket close
        // early, and returns an `io::Error` — mapped to `GitlabError::Decode`.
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
