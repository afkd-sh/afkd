# ADR-0045 — Jira integration: an issue trigger, write-back skill, and workflow transitions

Status: accepted (design); not yet implemented. Additive — a future vendor
provider alongside `trello`/`gitea`/`gitlab`/`github`; names no Jira vocabulary
in `engine`/`config`.

**Builds on [ADR-0005](0005-agentic-runtime.md)** (the `Trigger`/`drive` seam and
the supervisor's one-thread-per-service drive loop), **[ADR-0006](0006-provider-architecture.md)**
(the vendor-agnostic, key-blind core with vendors plugged in behind it),
**[ADR-0016](0016-watch-daily-hourly-triggers.md)** (the host/poll model every
existing trigger follows and the no-overlap single-slot fire rule),
**[ADR-0017](0017-skill-resolution-and-linking.md)** / **[ADR-0021](0021-skill-flatten-kebab-case.md)**
(skill resolution/linking and the kebab-case flatten) for the write-back path,
**[ADR-0031](0031-gitea-issue-trigger-and-pr-creation.md)** (the Gitea template
this record copies almost verbatim), **[ADR-0041](0041-gitlab-and-github-triggers.md)**
(the three-parallel-providers precedent), and **[ADR-0044](0044-skill-host-dependencies.md)**
(a skill declaring its host executables via `requires-executables`). This record
decides **how** afkd would integrate [Jira](https://www.atlassian.com/software/jira)
as one more work source — an **issue trigger** (read side), a bundled write-back
**skill** (write side), workflow **transitions** as the lifecycle actions, and the
config/DSL surface — by the same analogy ADR-0031/0041 drew for the forges, so a
later implementer executes a settled design rather than improvising. It is a
decision artifact: **no code, no crate, no skill, no config, no test** is created
here, only prose and illustrative sketches. It **references** ADR-0031/0041; it
modifies neither them nor their code.

afkd already integrates work sources — Trello (`crates/trello`), and by
ADR-0031/0041 the forges Gitea/GitLab/GitHub — through exactly one shape: a
**trigger** that polls a source, claims a unit, drives it through `on_trigger`,
and reflects the lifecycle back at `on_start`/`on_finish`/`on_fail`, paired with a
bundled **skill** (flat Python, stdlib-only — `skills/gitea/`: `SKILL.md`,
`list_comments.py`, `post_comment.py`, `open_pr.py`) that writes back mid-run. The
whole of this ADR is "build the Jira equivalents of that shape, by analogy, before
writing any of them" — one issue trigger, workflow transitions where the forges
close, and a bundled comment+transition skill where the forges open a PR.

> **Investigation basis.** The `/rest/api/2/…` surface (and the Cloud-only
> `/rest/api/3/…`) cited below is drawn from the **public Jira REST API
> documentation** — [developer.atlassian.com](https://developer.atlassian.com)
> (Jira Cloud platform REST v2/v3, and the Jira Server/Data Center REST docs). The
> paths and payloads named are read from those docs; what was **not** exercised is
> **behaviour**: no authenticated write, claim race, transition lookup, or permission
> check was run against a live Jira or a `*.atlassian.net` instance. Concurrency and
> auth semantics are therefore **reasoned, not
> tested**, and exact paths/params can drift across API and product versions (see
> Consequences). As in ADR-0031/0041, the *decisions* are kept independent of any
> single path detail, and the implementer **must re-verify every cited endpoint**
> against the target instance's API version at implementation time.

---

## Context

A service in afkd fires on exactly one `trigger` (ADR-0005). Today the core kinds
(`interval`/`watch`/`daily`/`hourly`, ADR-0016) and the vendor families `trello`
and — by ADR-0031/0041 — the forges exist. A trigger answers one question — *when
does this service fire, and with what work unit?* — and a vendor answers it by
polling its source, claiming a unit, driving it through `on_trigger`, and
reflecting progress back. The lifecycle write-back at `on_start`/`on_finish`/
`on_fail` is the trigger's own; the *agent's* write-back (posting a comment
mid-run) is a **skill**, not the trigger.

**A. Context & drivers.** Jira is the dominant **enterprise** issue tracker, so
the value is enterprise reach behind the **unchanged `engine::Trigger` seam**
(ADR-0005/0006) and the **flat-Python, stdlib-only skill convention**
(ADR-0017/0021/0044). Framed as forge parity, Jira is "the Gitea/GitLab/GitHub
story, one more vendor": poll issues → claim → drive → reflect, plus a bundled
write-back skill. The audience is an implementer of a future `crates/jira`,
who should find every open decision settled here. The task asks how afkd would
adopt Jira the way it adopted the forges — but Jira differs on two axes that shape
the design: work items move by **workflow transition**, not a free open/closed
state, and Jira's native selector is **JQL** (Jira Query Language), a richer gate
than a forge's single source-label filter.

The governing constraint is ADR-0006's SoC line: the core (`afkd-engine`,
`afkd-config`) must stay **vendor-agnostic and key-blind**. It names no Trello,
Gitea, GitLab, or GitHub vocabulary today and must name no Jira vocabulary
tomorrow; everything Jira-specific lives in a future `crates/jira` behind the
unchanged `Trigger` trait, and credentials are held by the vendor, never by the
engine. Per ADR-0041, this is **another parallel vendor provider**, not a shared
"issue-tracker" trait — the core never sees one, and Jira's transition/JQL model
diverges from the forges exactly where a shared domain seam would leak.

---

## Decision Drivers

- **Architectural consistency.** Reuse the `Trigger::drive` seam (ADR-0005) and
  the provider SoC (ADR-0006) unchanged; a new vendor must look like `gitea`, not
  a special case.
- **Host/poll model.** Every existing trigger is host-driven and poll-based
  (ADR-0016). afkd has **no inbound-listener seam**; introducing one for webhooks
  is a far larger change than a poll loop, and was already deferred by
  ADR-0031/0041.
- **Concurrency + crash recovery.** A claim must survive multiple afkd instances and
  a worker crash without stranding or double-claiming an issue. (At the time, a claim
  also respected an in-process concurrency ceiling — the in-flight `HashSet` +
  `SlotGuard` discipline the forges used; that per-service fan-out was since removed,
  so a trigger runs one unit at a time.)
- **Key-blind credential handling.** Auth must be held by the vendor crate and
  redacted in `Debug`, exactly as `GiteaConfig`/`BoardConfig` do today (ADR-0006).
- **Reuse the established write-back pattern.** Prefer the skill machinery in place
  (ADR-0017/0021/0044) over new engine surface area.
- **Minimal new surface area** and **testability**: any new seam must be fakeable
  the way `crates/gitea` fakes its `GiteaClient` with an in-memory `MockClient`.

---

## B. Jira surface & variants

Cited to [developer.atlassian.com](https://developer.atlassian.com); **behaviour
not tested** (see Investigation basis). Only the surface these capabilities
exercise is listed — not exhaustive.

- **Cloud vs. Server/Data Center.** Jira Cloud is Atlassian-hosted at a fixed
  `*.atlassian.net` domain over mandatory TLS; Jira Server / Data Center (DC) is
  self-hosted under an arbitrary base URL. Both expose a REST API rooted at the
  instance's base URL.
- **REST v2 vs. v3.** Both Cloud and Server/DC expose **`/rest/api/2`**; only Cloud
  additionally exposes **`/rest/api/3`**. The difference that matters is comment and
  description **bodies**: v3 uses **ADF** (Atlassian Document Format — rich text as
  a nested JSON document), while v2 uses **plain-string** bodies. v3 also
  supersedes some search endpoints on Cloud (below).
- **Projects, issue keys.** A Jira project has a key (`PROJ`); an issue key is
  `PROJ-123`, the natural work-unit id — Jira's analogue of Gitea's per-repo
  `{index}` / GitLab's `:iid` / the Trello `card.id`, threaded through the run env
  and `$AFKD_SCRATCH_DIR` as `JIRA_ISSUE_KEY`.
- **JQL** (Jira Query Language) is the native, most expressive selection mechanism
  — a forge's `source_label` filter is a degenerate special case of it (see D).
- **Search.** `POST /rest/api/2/search` takes a `jql` body and returns matching
  issues (paginated by `startAt`/`maxResults`). **Version-drift note (not a
  blocker):** on Cloud the older `GET/POST /rest/api/2/search` is being superseded
  by `POST /rest/api/3/search/jql`; Server/DC keeps `/rest/api/2/search`. The
  implementer re-verifies the live search path.
- **Comments API.** `GET` and `POST /rest/api/2/issue/{key}/comment`. A v2 `POST`
  takes a plain-string `body`; the v3 equivalent takes an ADF document.
- **Workflows / transitions.** An issue does **not** carry a free status set;
  it moves between statuses by executing a **transition**, and the available
  transitions are **workflow-scheme-specific** and looked up per issue:
  `GET /rest/api/2/issue/{key}/transitions` lists the transitions valid *right now*
  (each with an `id` and a `name`), and `POST /rest/api/2/issue/{key}/transitions`
  with `{"transition": {"id": "<id>"}}` executes one. This is the single biggest
  shape difference from the forges, whose lifecycle is a plain `close`.
- **Assignee / labels.** `PUT /rest/api/2/issue/{key}` with an `assignee` and/or
  `labels` field, or the dedicated `PUT /rest/api/2/issue/{key}/assignee`. Labels
  are plain strings on the issue.
- **Identity.** `GET /rest/api/2/myself` returns the authenticated account's stable
  identity (`accountId` on Cloud; `key`/`name` on Server/DC), used by the watermark
  (G/§ agent-reply-identification).

### Considered options — Cloud-only vs. both variants, and v2 vs. v3

**Option A — Cloud only, target v3/ADF.** Ride Cloud's newest surface.

- **Pros:** future-proof on Cloud; native rich-text comments.
- **Cons:** abandons every self-hosted Server/DC deployment (still common in
  enterprises); forces **ADF-JSON construction** into a stdlib-only Python helper
  for a plain "addressed in …" reply, for marginal gain.

**Option B — both variants, standardize on `/rest/api/2` plain-text bodies.**
One `base_url` knob spans Cloud and Server/DC (exactly as the forges' `base_url`/
`host` spans cloud and self-hosted, ADR-0041), the auth *mode* selected by
credential shape (C), **not** a separate variant flag; one code path posts
plain-string comment bodies against `/rest/api/2`, which both variants expose.

- **Pros:** covers Cloud **and** Server/DC with one path; the write-back skill
  stays trivial (no ADF); no variant flag to author.
- **Cons:** forgoes Cloud's richer ADF/v3 comments; rides an endpoint Cloud is
  nudging toward `/rest/api/3/search/jql` (version-drift-flagged, not a blocker).

> **DECISION (open-question 1): support both variants, standardized on
> `/rest/api/2`** (Option B). One `base_url` knob, auth mode by credential shape,
> plain-text comment bodies, one code path for Cloud and Server/DC. **Rejected:**
> Cloud-only/v3-ADF (Option A) — it strands self-hosted users and pushes ADF-JSON
> construction into a stdlib-only helper for marginal gain. **Deferred:** richer
> ADF/v3 bodies and the Cloud `/rest/api/3/search/jql` search path (see Deferred).

---

## C. Auth — key-blind, vendor-held (per ADR-0031)

Mirror the forges' env-merged secret, held by the vendor crate and redacted in
`Debug` as `<set>`/`<unset>` (the `GiteaConfig`/`BoardConfig` hand-written `Debug`).
The config author never writes a secret literal — the value is env-merged into the
worker child, with `$AFKD_SCRATCH_DIR` fallbacks like the forges, and **never named
by the engine**. The env contract:

- `JIRA_BASE_URL` — the instance base URL (`https://acme.atlassian.net` for Cloud,
  or a self-hosted host for Server/DC).
- `JIRA_EMAIL` — the Cloud account email (present ⇒ Cloud basic-auth mode).
- `JIRA_TOKEN` — a **Cloud API token** (used with `JIRA_EMAIL`).
- `JIRA_PAT` — a **Server/DC personal access token** (bearer, used when no email).
- `JIRA_PROJECT` — the project key (`PROJ`) for the `project`+`status` sugar (D).
- `JIRA_ISSUE_KEY` — the active issue key (`PROJ-123`), threaded by the trigger.

**Auth-mode selection — one helper, two header shapes, no variant flag:**

- If `JIRA_EMAIL` is set → **HTTP Basic** with
  `Authorization: Basic base64(JIRA_EMAIL:JIRA_TOKEN)` (Cloud email + API token).
- Else → `Authorization: Bearer <JIRA_PAT>` (Server/DC PAT).

The settings struct gets a **hand-written redacting `Debug`** (`<set>`/`<unset>`
for `token`/`pat`/`email`), exactly as `GiteaConfig`/`BoardConfig`.

---

## D. Trigger design — the read side

The decided read loop, mapped onto Jira's native primitives, mirroring the Gitea
trigger (`crates/gitea/src/trigger_issue.rs`).

### Selection — JQL primary, `project`+`status` as sugar

Config exposes a **`jql`** key for full control; **`project`** + **`status`** are
convenience sugar that lowers to a JQL string (e.g. `project = PROJ AND status =
"To Do"`). Rationale: JQL is Jira's idiomatic, most expressive selector; a forge's
`source_label` is a **degenerate special case** of a JQL `labels = …` clause. Poll
`POST /rest/api/2/search` with the JQL each `poll_interval` (Cloud newer:
`/rest/api/3/search/jql`, version-drift-flagged), identical in shape to the Gitea
issue poll and `IntervalTrigger` — reusing the monotonic `Clock::wait(stop)` for
the interval and stop-responsiveness (ADR-0005).

### Considered options — claiming / locking

Jira offers **assignee**, **labels**, workflow **transitions**, and **comments** as
candidate lock signals — a genuine design choice, as it was for Gitea.

**Option A — native assignee + a claim label.** Eligibility gate: the JQL (or the
`source_label` sugar) selects issues carrying a configured **source label** (e.g.
`afkd-ready`) and **not** the `afkd-claimed` label. To claim: `PUT` the issue to
set the assignee to the bot and add an `afkd-claimed` label, then **re-read** to
confirm no other instance claimed first.

- **Pros:** Jira serializes assignee/label writes **server-side**, so a
  re-read-after-write detects a lost race without any same-second tie-break; the
  claim is **visible in the Jira UI** (assigned + labelled), so a human sees what
  afkd is on; crash recovery is natural — a stale claim stays assigned/labelled for
  a human, and the JQL gate (`labels = afkd-ready AND labels != afkd-claimed`) keeps
  it off the ready queue meanwhile. This is the ADR-0031 decision, ported.
- **Cons:** needs assign/label permission; two requests to claim; the stale-claim
  recovery policy is a judgement call left to the implementer (a TTL re-check or
  human-only recovery).

**Option B — workflow-transition-as-claim.** Move the issue to an "In Progress"
status as the claim signal.

- **Cons:** transitions are **workflow-scheme-specific** — not every project has a
  claim status, and the transition name/id varies per scheme — so it is **not
  portable**. Rejected as the primary claim for that reason.

**Option C — comment-marker claim (the Trello mechanism).** Post an `[afkd-claim]`
comment and re-read.

- **Cons:** ignores Jira's better native primitives; invisible as a *status* (a
  buried comment); re-implements a same-second race tie-break server serialization
  makes unnecessary.

> **DECISION (open-question 2): native assignee + an `afkd-claimed` label**
> (Option A), gated by the JQL/source-label eligibility filter. **Rejected:**
> transition-as-claim (Option B) — not portable, because transitions are
> workflow-scheme-specific and not every project has a claim status;
> comment-marker (Option C) — kept as the documented **fallback** for an instance
> where afkd may only comment, not assign/label. (At the time, an in-process
> concurrency ceiling — the in-flight `HashSet` + `SlotGuard` discipline, freed on
> normal return **and** on a caught panic — capped concurrent runs; that per-service
> fan-out was since removed, so a trigger runs one unit at a time regardless of how
> the cross-instance claim is held.)

As ADR-0031/0041 stress: `on_start`'s `assign_me`/`label_add` **reflect** the
claim's status; they are **not** the concurrency primitive. The race-detecting
claim write — the assignee/label `PUT` plus the confirming re-read — runs **inside
the drive loop before `on_start` fires**, exactly as `crates/gitea` writes its
claim in `drive`, not in a lifecycle verb.

### Lifecycle actions = workflow transitions

Where the forges `close`, Jira **transitions**. So `on_start`/`on_finish`/`on_fail`
carry a **transition name** (mirroring Trello's `move_to`), executed by looking up
`GET /rest/api/2/issue/{key}/transitions` (resolve name → id against the *current*
valid set) then `POST .../transitions`. The claim-reflection verbs `assign_me` /
`unassign` / `label_add "…"` / `label_remove "…"` carry over from the forges
unchanged. A transition whose name is not currently valid for the issue is a
run-time failure the drive loop surfaces (the transition set is per-issue, so it
cannot be validated at config-load time — noted for the implementer).

### Comment-watermark feedback delta

Reuse the forge scheme (ADR-0031/0041): after a round the bot `POST`s one reply
comment ("addressed in `<sha>`: …"), and eligibility compares each comment's
`updated` timestamp against that marker (or the bot's last transition timestamp).
Human feedback newer than the marker re-arms the issue; nothing newer leaves it
idle. The multi-round correctness fix (excluding the bot's own replies) is
specified below under **Agent-reply-identification**.

### Considered options — polling vs. webhooks

**Option A — poll `POST /rest/api/2/search`** with the JQL each `poll_interval`.
Zero new engine seam; reuses `Clock::wait(stop)`; consistent with every existing
trigger (ADR-0016); works behind NAT/firewall; trivially fakeable with a
`MockClient`. Cons: latency bounded by `poll_interval`.

**Option B — Jira webhooks** (Jira has a webhook-registration API). Near-instant,
no idle polling. Cons: needs the **inbound-listener seam afkd does not have** and
ADR-0006/0016 deliberately avoided; needs a reachable URL, TLS, and signature
verification; harder to fake; still needs a reconcile poll for missed deliveries,
so it does not even remove the poll path.

> **DECISION: poll (Option A)** — architectural consistency with every existing
> trigger and the absence of an inbound-listener seam decide it, exactly as
> ADR-0031/0041. Webhooks are **deferred** as an additive optimization layer over
> the same claim/reconcile logic, not a replacement (see Deferred).

---

## E. Skill design — the write side

A bundled **flat-Python, stdlib-only** skill copying `skills/gitea/`'s shape (one
`skills/jira/` folder — `SKILL.md` + helpers, ADR-0017/0021/0044). The skill reads
`JIRA_*` / `JIRA_ISSUE_KEY` from the env afkd merged, exactly as the gitea skill
reads `GITEA_*`.

> **DECISION (open-question 3): the script set is `list_comments.py`,
> `post_comment.py`, `transition_issue.py`.** **No `create_issue.py`** in the
> baseline — issue creation is off the read → work → comment → transition path and
> is **deferred**. **Explicitly no `open_pr`** — Jira has **no PR concept**; PR
> creation is a forge skill's job, composed alongside (F). **Rejected:** a fatter
> baseline including `create_issue.py` — it widens the surface for a capability the
> core loop never uses.

The `SKILL.md` frontmatter declares **`requires-executables: [python3]`** per
ADR-0044 — **no `git`**: the jira skill makes no local git call (unlike the forge
skills, whose `open_pr.py` pushes a branch). Each helper reads the issue key and
credentials from the env, taking the path on the command line (`CLAUDE_PLUGIN_ROOT`
is not exported into Bash subprocesses, ADR-0017), exactly as `skills/gitea/`:

```text
# skills/jira/SKILL.md frontmatter — illustrative only, NOT authored here
---
name: jira
description: Read and post comments on the Jira issue this run works on, and move
  it through a workflow transition. Use it to list what reviewers have said, to
  reply once feedback is addressed (the reply marks the round done), and to
  transition the issue (e.g. to "In Review") — not routine chatter.
allowed-tools: Bash(*/post_comment.py *), Bash(*/transition_issue.py *), Bash(*/list_comments.py)
requires-executables: [python3]
---
```

`transition_issue.py "In Review"` resolves the transition name against
`GET /rest/api/2/issue/{key}/transitions` and `POST`s its id — the skill-side
counterpart to the trigger's lifecycle transitions, for a mid-run move the agent
chooses.

---

## F. Cross-vendor composition

Jira has no PR, so a Jira-triggered flow that opens a PR composes **two** skills
side by side: the **jira skill** (comment + `transition_issue`) **and** a **forge
skill** (`gitea/open_pr`, `github/open_pr`, or `gitlab/open_mr`). Jira transitions
the issue; the forge opens the PR and links back to `PROJ-123` in the PR body. This
is the "Jira has no PR" boundary made concrete — PR creation stays strictly a forge
skill (ADR-0031/0041), and this ADR invents no jira `open_pr`. The worked example
below shows it end to end.

---

## G. Config / DSL surface

A proposed `trigger jira { … }` block, **illustrative only — not a grammar
addition**, parallel to ADR-0031's `trigger gitea { … }` and ADR-0041's
`gitlab`/`github` sketches. The keys are pinned so the implementer has no naming
decisions left: `base_url`; `project`/`jql` (selection); `email`/`token`/`pat`
(auth, redacted); `source_label`; `max_attempts`; `poll_interval`;
`on_start`/`on_finish`/`on_fail` carrying **transition names** plus the claim verbs.

```text
# ── Jira ──  illustrative only — NOT a grammar addition
service ship_jira_issues {
  root "/home/user/Projects/acme"

  trigger jira {
    base_url      "https://acme.atlassian.net"   # or a self-hosted Server/DC host
    project       "PROJ"                          # sugar; or a full `jql "…"`
    status        "To Do"                         # sugar; lowers to a JQL clause
    email         "bot@example.com"               # present ⇒ Cloud Basic; redacted
    token         "REPLACE_ME"                    # Cloud API token; redacted in Debug
    # pat         "REPLACE_ME"                    # Server/DC bearer (use instead of email+token)
    source_label  "afkd-ready"                    # eligibility gate (a JQL labels clause)
    max_attempts  3
    poll_interval 30s

    on_start  { assign_me; label_add "afkd-claimed" }        # reflect the claim (race PUT is in the drive loop)
    on_finish { transition "Done" }                          # workflow transition, not a bare close
    on_fail   { label_remove "afkd-claimed"; unassign }      # release for a human
  }

  on_trigger { run_workflow ship_task }
}
```

The full-control form replaces the `project`/`status` sugar with a single
`jql "project = PROJ AND statusCategory != Done AND labels = afkd-ready AND labels != afkd-claimed"`.

---

## H. Base-URL test seam

`JIRA_BASE_URL` routes **all** API traffic, so the client is **loopback-e2e-able**
like the forges: the client parses `base_url` and connects to its host/port (as
gitea's `connection()` does), and the trigger's `MockClient` needs no network.
**Cloud specifics that complicate stubbing, called out — not papered over:**

- Cloud is a fixed `*.atlassian.net` domain with **mandatory TLS**. The API-token
  **basic-auth** read/comment/transition path **is** stubbable by pointing
  `JIRA_BASE_URL` at a loopback host serving the v2 shapes.
- Cloud's `/rest/api/3` **ADF** response shapes and any **OAuth 3LO** flow are
  **not** loopback-identical to a self-hosted base URL, so those paths are **not**
  seam-parity with the forges — flagged here, mirroring the vendor base-URL note
  that Trello is not loopback-able. Standardizing on v2 (B) keeps the tested path
  loopback-identical.
- **Server/DC** self-hosted under an arbitrary base URL is identical to the forge
  seam.

The eventual implementation is written **red-first**, mirroring `crates/gitea`
(`trigger_issue.rs`'s `#[cfg(test)]` module drives an in-memory `MockClient` and a
fake clock — **no network**): a fakeable `JiraClient` trait over plain value types
with a scripted `MockClient`, and table-driven trigger tests asserting claim,
eligibility (source label / JQL), panic-swallow keeping the poll loop alive,
the transition name→id lookup, and the review-loop watermark — the real
HTTP client written last, behind the trait the tests pin. **No test is created
here.**

---

## Agent-reply-identification across rounds

The multi-round watermark must not count the **bot's own** reply comments as "new"
feedback. Jira comment objects carry an `author` with a **stable identity** —
`accountId` (Cloud) / `key`/`name` (Server/DC). The bot discovers its own identity
**once** via `GET /rest/api/2/myself`. Eligibility is then a **human-authored**
comment (author identity ≠ the bot's) whose `updated` is newer than the bot's last
marker comment (or last transition timestamp). Excluding the bot's replies **by
author identity, not merely by timestamp**, is what keeps "new since" correct
across iteration rounds — the failure it prevents is a timestamp-only watermark that
re-arms on the bot's own reply, looping forever. This ADR **accounts for that failure
in the design**; it does **not** fix it in code (that is out of scope).

---

## I. Considered options / trade-offs / consequences

The load-bearing options are settled inline above; collected here with the
deciding driver:

- **Cloud-only vs. both variants** → both, v2-standardized (B): covers Server/DC
  too, keeps the skill ADF-free; forgoes Cloud rich comments (deferred).
- **Claim mechanism** → native assignee + label (D): server-serialized,
  UI-visible, portable; transition-as-claim is workflow-scheme-specific and not
  portable; comment-marker is the documented fallback.
- **Polling vs. webhooks** → poll (D): no inbound-listener seam; webhooks deferred.
- **JQL vs. project+status** → JQL primary, project+status sugar (D): JQL is Jira's
  expressive native selector, source-label is a degenerate case of it.
- **Rollout / migration.** Jira is **additive**: a new `crates/jira` + one bundled
  skill + one factory registration in `afkd-app` next to gitea, **no engine
  change**. It is a **parallel provider** per ADR-0041, **not** a shared forge
  trait — Jira's transition/JQL/ADF model diverges from the forges exactly where a
  shared domain seam would leak.

---

## Decision Outcome

- **A polling Jira issue trigger** in a future `crates/jira/` vendor crate, behind
  the **unchanged** `Trigger` seam, selecting by **JQL** (with `project`+`status`
  sugar), claiming via **native assignee + an `afkd-claimed` label** gated by a
  source label, and **workflow transitions** (name→id lookup) as the
  `on_start`/`on_finish`/`on_fail` lifecycle actions. (The in-flight `HashSet` +
  `SlotGuard` per-service concurrency the forges originally carried was since
  removed — a trigger runs one unit at a time.) *Deciding driver:*
  architectural consistency with every poll-driven forge trigger and Jira's
  server-serialized native primitives.
- **Both Cloud and Server/DC, standardized on `/rest/api/2`** plain-text bodies,
  spanned by one `base_url` knob with the auth mode selected by credential shape
  (Cloud `base64(email:token)` Basic vs. Server/DC `Bearer PAT`). *Deciding
  driver:* one code path covers both variants and keeps the write-back skill
  ADF-free; richer ADF/v3 is deferred.
- **A bundled write-back skill** (`skills/jira/`) with **`list_comments.py`,
  `post_comment.py`, `transition_issue.py`** — flat Python, stdlib-only,
  `requires-executables: [python3]` (no `git`); **no `create_issue.py`**
  (deferred), **no `open_pr`** (Jira has no PR — PR creation composes a forge skill
  alongside). *Deciding driver:* it reuses the skill machinery (ADR-0017/0021/0044)
  and keeps the core vendor-agnostic.
- **The watermark distinguishes bot from human by author identity**
  (`accountId`/`name` + `GET /myself`), keeping "new since" correct across rounds
  and never re-arming on the bot's own reply.

This is a **decision, not an implementation**: no crate, skill, script, config, or
test is created by this ADR — the only change beyond this record is its
`docs/adr/README.md` index row.

---

## Consequences

- **Consistent with the forge precedent.** Jira slots into the same
  trigger-plus-skill shape, behind the unchanged `Trigger`/`drive` seam and the
  provider SoC; nothing in `engine`/`config` learns a Jira word.
- **Transition/JQL is the one shape difference.** Where the forges `close`, Jira
  looks up and executes a workflow transition (per-issue, so config-load can't
  validate it); where a forge filters by one source label, Jira selects by JQL
  (source-label as a degenerate clause). Both stay local to `crates/jira`.
- **Implementation cost, when it happens:** one new `crates/jira/` provider crate
  (`client`/`settings` + `MockClient`, one issue trigger — a review trigger is a
  natural follow-up), one factory registration in `afkd-app`, and one bundled
  skill (`skills/jira/`, three helpers). No change to the `Trigger` trait, the
  lifecycle, shutdown, or any existing trigger.
- **Surface cited, behaviour not tested.** Every cited path comes from the public
  Jira REST docs; no authenticated write/claim race/transition lookup was run.
  Concurrency and auth semantics are reasoned, not tested.
- **v2/plain-text is a genuine simplification.** Standardizing on `/rest/api/2`
  keeps the skill trivial but forgoes Cloud's ADF/v3 comments and rides an endpoint
  Cloud is nudging toward `/rest/api/3/search/jql` — an accepted, version-drift-
  flagged trade-off (ADF/v3 is a named Deferred item).
- **Cloud stubbing is not identical to the forges.** Basic-auth over a loopback
  base URL stubs fine; OAuth 3LO and ADF responses do not — section H calls this
  out rather than claiming seam parity, the honest position the vendor base-URL
  note already takes for Trello.
- **Claim portability.** Native assignee + label needs assign/label permission and
  a workflow that tolerates the claim; the comment-marker fallback covers an
  instance that can only comment.
- **Version-drift caveat.** Exact `/rest/api/2` (and `/rest/api/3`) paths, params,
  and payloads can shift across Jira versions; the *decisions* are independent of
  any single path, but the implementer **must re-verify every cited endpoint**
  against the target instance's API version at implementation time.

---

## Deferred / open questions

- **Webhooks** as a low-latency layer over the same claim/reconcile logic — needs
  the inbound-listener seam afkd does not have (deferred by ADR-0016/0031/0041);
  revisit if poll latency hurts.
- **ADF / REST v3 rich comments** and the Cloud `/rest/api/3/search/jql` search
  path — adopt once the write-back skill needs rich bodies or the v2 search path is
  retired on Cloud.
- **OAuth 3LO / short-lived-token auth** — the baseline is one long-lived secret
  per trigger (Cloud API token or Server/DC PAT), env-merged and redacted.
- **`create_issue.py`** — issue creation as a fourth helper, off the core
  read → work → comment → transition path.
- **A `jira` review trigger** — a second trigger kind iterating on issues with
  unaddressed feedback (the `gitea_pr_review` analogue), if the review loop wants
  its own service; the watermark design above already supports it.
- **Thread-resolution watermark** — Jira comment threading / the Cloud "resolve"
  affordances as the "addressed" marker, replacing the reply-comment + timestamp
  scheme.
- **Exact claim/source label names** (`afkd-ready`/`afkd-claimed`), the default
  `on_finish` transition name, and the stale-claim recovery policy (human-only vs.
  a TTL re-check).

---

## Appendix — JQL / auth

**JQL cheat-sheet (eligibility / claim).** Cited to
[developer.atlassian.com](https://developer.atlassian.com) (JQL reference);
behaviour reasoned, not run against a live instance.

```text
# eligible = in this project, not done, ready-labelled, not already claimed
project = PROJ AND statusCategory != Done AND labels = afkd-ready AND labels != afkd-claimed
```

**Search request shape** (`POST /rest/api/2/search`; Cloud newer:
`POST /rest/api/3/search/jql`):

```json
{ "jql": "project = PROJ AND labels = afkd-ready AND labels != afkd-claimed",
  "startAt": 0, "maxResults": 50, "fields": ["summary", "labels", "assignee", "status"] }
```

**Auth header table** (C):

| Variant       | Credential              | Header                                        |
|---------------|-------------------------|-----------------------------------------------|
| Cloud         | email + API token       | `Authorization: Basic base64(email:token)`    |
| Server / DC   | personal access token   | `Authorization: Bearer <PAT>`                 |

**Transition lookup → execute pair** (`{key}` = `PROJ-123`):

```text
GET  /rest/api/2/issue/{key}/transitions        # → [{ "id": "31", "name": "In Review" }, …]
POST /rest/api/2/issue/{key}/transitions        # body: { "transition": { "id": "31" } }
```

All endpoints cited to [developer.atlassian.com](https://developer.atlassian.com);
anything reasoned rather than run against a live instance is marked as such
(Investigation basis).

---

## Worked end-to-end example

One narrative, shown as fenced **illustrative** DSL + skill-invocation sketches
(not runnable files): issue `PROJ-123` selected by JQL → claimed (assign + label)
→ agent works in its worktree → `post_comment.py` reply → `transition_issue.py "In
Review"` → an optional forge PR via `github/open_pr` linking back to `PROJ-123`.

```text
# 1. The trigger polls, selects PROJ-123 by JQL, and claims it in the drive loop
#    (assignee=bot + label afkd-claimed, PUT then re-read to win the race),
#    then fires on_start { assign_me; label_add "afkd-claimed" } to reflect it.
#    JIRA_ISSUE_KEY=PROJ-123 is merged into the run env + $AFKD_SCRATCH_DIR/issue/key.

# 2. on_trigger runs the workflow; the agent works in its worktree, commits a branch.

# 3. The agent replies on the issue (the reply marks the round done):
!`"${CLAUDE_PLUGIN_ROOT}/skills/jira/post_comment.py" "Addressed in <sha>: added the retry guard."`

# 4. The agent transitions the issue to In Review (name→id lookup, then POST):
!`"${CLAUDE_PLUGIN_ROOT}/skills/jira/transition_issue.py" "In Review"`

# 5. Jira has no PR — compose a FORGE skill to open the PR, linking back to PROJ-123:
!`"${CLAUDE_PLUGIN_ROOT}/skills/github/open_pr.py" "PROJ-123: add the retry guard"`
#    (the forge skill embeds the back-link to PROJ-123 in the PR body)
```

The transition in step 4 mirrors `on_finish { transition "Done" }` in the config
sketch (G): the same lookup→execute pair, one chosen mid-run by the agent, the
other reflected by the trigger's lifecycle.
