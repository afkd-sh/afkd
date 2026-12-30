# ADR-0041 — GitLab and GitHub triggers, modeled on Gitea

Status: accepted; **implemented**. Additive — a pair of
vendor providers alongside `trello`/`gitea`; names no GitLab or GitHub
vocabulary in `engine`/`config`.

**Builds on [ADR-0005](0005-agentic-runtime.md)** (the `Trigger`/`drive` seam and
the supervisor's one-thread-per-service drive loop), **[ADR-0006](0006-provider-architecture.md)**
(the vendor-agnostic, key-blind core with vendors plugged in behind it),
**[ADR-0016](0016-watch-daily-hourly-triggers.md)** (the host/poll model every
existing trigger follows and the no-overlap single-slot fire rule), and
**[ADR-0031](0031-gitea-issue-trigger-and-pr-creation.md)** (the Gitea template
this record copies almost verbatim). It reuses **[ADR-0017](0017-skill-resolution-and-linking.md)**
/ **[ADR-0021](0021-skill-flatten-kebab-case.md)** (skill resolution/linking and
the kebab-case flatten) for the write-back path. This record decides **how** afkd
would integrate **GitLab** and **GitHub** as two more work sources — each with an
intake trigger and an MR/PR-review trigger — by the same analogy ADR-0031 drew
for Gitea, so a later implementer executes a settled design rather than
improvising. It settled the design as prose and illustrative sketches; the
implementation — the `gitlab`/`github` crates, skills, config, and tests —
landed in follow-up commits.

afkd already integrates Trello (`crates/trello`) and, by ADR-0031, Gitea
(`crates/gitea`: `client.rs`, `settings.rs`, `common.rs`, `trigger_issue.rs`,
`trigger_pr.rs`) through exactly one shape — a **trigger** that polls a work
source, claims a unit, drives it, and reflects progress back, paired with a
bundled **skill** that writes back mid-run. The whole of this ADR is "build the
GitLab and GitHub equivalents of that shape, by analogy, before writing any of
them," and — the intellectually load-bearing part — **decide whether the three
forges share one abstraction or stay three parallel providers.**

> **Investigation basis.** The REST (and, for GitHub, GraphQL) surface cited
> below is drawn from each vendor's **published API documentation** —
> [docs.gitlab.com](https://docs.gitlab.com) (`/api/v4`) and
> [docs.github.com](https://docs.github.com) (REST `v3` + the GraphQL API). The
> paths and payloads named are read from those docs; what was **not** exercised
> is **behaviour**: no authenticated write, claim race, or permission check was
> run against gitlab.com, a self-managed GitLab, github.com, or a GitHub
> Enterprise Server (GHES) instance.
> Concurrency and auth semantics are therefore reasoned, not tested, and exact
> paths/params can drift across API versions (see Consequences). As in ADR-0031,
> the *decisions* are kept independent of any single path detail, and the
> implementer **must re-verify every cited endpoint** at implementation time.

---

## Context

A service in afkd fires on exactly one `trigger` (ADR-0005). Today the core
kinds (`interval`/`watch`/`daily`/`hourly`, ADR-0016) and two vendor families
exist: `trello`, and — by ADR-0031 — `gitea` (a `gitea` issue trigger plus a
`gitea_pr_review` iteration trigger, both in `crates/gitea` behind the unchanged
`Trigger` trait). A trigger answers one question — *when does this service fire,
and with what work unit?* — and a vendor answers it by polling its source,
claiming a unit, driving it through `on_trigger`, and reflecting the lifecycle
back at `on_start`/`on_finish`/`on_fail`. The agent's mid-run write-back is a
**skill**, not the trigger.

GitLab and GitHub are hosted Git forges with first-class issue trackers, merge
requests / pull requests, and documented REST APIs (GitHub adds a GraphQL API).
The task asks how afkd would adopt each of them the same way it adopted Gitea:
poll a project/repo for eligible work, claim it, open and iterate a
merge/pull request, reflecting progress with the forge's native
assignee/label/state primitives. Deciding this now — in particular whether the
three forges collapse behind one seam — de-risks the eventual implementation and
keeps it faithful to the provider architecture (ADR-0006).

The governing constraint is ADR-0006's SoC line: the core (`afkd-engine`,
`afkd-config`) must stay **vendor-agnostic and key-blind**. It names no Trello
or Gitea vocabulary today and must name no GitLab or GitHub vocabulary tomorrow;
everything vendor-specific lives in a vendor crate behind the unchanged
`Trigger` trait, and credentials are held by the vendor, never by the engine.

---

## Decision Drivers

- **Architectural consistency.** Reuse the `Trigger::drive` seam (ADR-0005) and
  the provider SoC (ADR-0006) unchanged; a new vendor must look like `gitea`, not
  a special case.
- **Host/poll model.** Every existing trigger is host-driven and poll-based
  (ADR-0016). afkd has **no inbound-listener seam**; introducing one for webhooks
  is a far larger change than a poll loop, and was already deferred by ADR-0031.
- **Concurrency + crash recovery.** A claim must survive multiple afkd instances and
  a worker crash without stranding or double-claiming a unit. (At the time, a claim
  also respected an in-process concurrency ceiling — the in-flight `HashSet` +
  `SlotGuard` discipline `crates/gitea` used; that per-service fan-out was since
  removed, so a trigger runs one unit at a time.)
- **Key-blind credential handling.** Token auth must be held by the vendor crate
  and redacted in `Debug`, exactly as `GiteaConfig` does today (ADR-0006).
- **Reuse the established write-back pattern.** Prefer the skill machinery in
  place (ADR-0017/0021) over new engine surface area.
- **Minimal new surface area** and **testability**: any new seam must be fakeable
  the way `crates/gitea` fakes its `GiteaClient` with an in-memory `MockClient`.

---

## Decision — shared vs. parallel providers

**Decision: three parallel vendor providers** — the existing `crates/gitea`, a
future `crates/gitlab`, and a future `crates/github` — **not** one shared
"forge / issue-and-PR" abstraction behind a common trait. This is the
load-bearing call, and it is grounded in **ADR-0006**.

*Why parallel.* ADR-0006's core is already vendor-blind: it names no vendor and
holds no keys, and each vendor lives behind the **unchanged** `Trigger` trait.
The core therefore **gains nothing** from a shared forge trait — it never sees
one; it only ever calls `Trigger::drive`. Meanwhile the three forges diverge
exactly where a shared domain seam would hurt:

- **resolve-conversation** — Gitea exposes **no** resolve API (ADR-0031,
  verified); GitLab resolves discussions **via REST**; GitHub resolves review
  threads **only via GraphQL**. Three incompatible mechanisms for the same idea.
- **work-unit vocabulary** — GitLab has **merge requests (MRs)**, GitHub has
  **pull requests (PRs)**, and each has its own notion of issues vs.
  notes/discussions vs. review comments.
- **addressing** — GitLab addresses a **project id or path-with-namespace**;
  GitHub addresses **owner/repo**; Gitea addresses **owner/repo** too but under a
  different API root.

A common forge trait would be a **leaky lowest-common-denominator**: it would
either strand each vendor's better primitives (GitLab's REST resolve, GitHub's
GraphQL resolve) behind the weakest common shape, or grow vendor-`if`s inside a
notionally shared type. Both are worse than keeping each vendor's oddities
**local to its crate** — which is precisely the separation of concerns ADR-0006
buys, and the property that let ADR-0031 add Gitea without touching the engine.

*The alternative's trade-off (stated, not hidden).* A shared forge crate **would**
cut the repeated claim/poll/`SlotGuard` scaffolding across three near-identical
providers — genuine duplication. The ADR acknowledges that cost and offers, as a
**deferred** item, extracting the shared *drive-loop mechanics* (the in-flight
`HashSet`, the `SlotGuard` slot discipline, the poll cadence over
`Clock::wait(stop)`) into a helper **without** a shared forge *domain* trait —
i.e. share the plumbing, not the vendor vocabulary. That keeps ADR-0006's core
untouched and leaves each vendor's resolve/addressing/vocabulary quirks local.
It was deferred at authoring; it later landed as the shared `afkd-forge` base
(see Deferred).

Everything below assumes the parallel-providers decision and specifies each
vendor concretely so the implementer has no open naming or shape questions.

---

## Two triggers per vendor

Each vendor mirrors Gitea's full seam — Gitea ships a `gitea` issue trigger and a
`gitea_pr_review` iteration trigger (`crates/gitea/src/trigger_issue.rs`,
`trigger_pr.rs`). Per vendor there is an **intake** trigger (issue / MR-or-PR
opened-updated, gated by a source label and comment eligibility) and an
**MR/PR-review** trigger (the feedback-iteration loop). The trigger-kind tokens
are pinned:

| Vendor  | Intake kind | Review kind          |
|---------|-------------|----------------------|
| GitLab  | `gitlab`    | `gitlab_mr_review`   |
| GitHub  | `github`    | `github_pr_review`   |

This matches the reference (`gitea`/`gitea_pr_review`) rather than narrowing to
intake-only. The write-back skills (`gitlab/…`, `github/…` comment + MR/PR) are
referenced **by analogy** and **deferred** at authoring; they landed later
alongside the crates (`skills/gitlab`, `skills/github`).

---

## Config surface — pinned keys

Two **illustrative DSL sketches** follow, each **illustrative only — not a
grammar addition**, parallel to ADR-0031's `trigger gitea { … }` sketch. The
concrete keys are pinned so the implementer has no naming decisions left.

**Shared across both vendors** (parallel to gitea): `token`, `source_label`,
`max_attempts`, `poll_interval`, and the lifecycle blocks
`on_start`/`on_finish`/`on_fail` with the verbs `assign_me` / `unassign` /
`label_add "…"` / `label_remove "…"` / `close` (the `LifecycleAction` set from
`crates/gitea/src/settings.rs`). The **review** trigger adds `author_me` (only
the bot's own MRs/PRs are eligible) and drops `source_label`, exactly as gitea's
PR-review kind does.

**Per-vendor differences, called out explicitly:**

- **GitLab** — the addressing key is **`project`**
  (`"group/subgroup/widgets"`, a path-with-namespace; a numeric project id is
  also accepted). The instance key is **`base_url`** (`"https://gitlab.com"` for
  cloud, or an arbitrary host for self-managed; the API lives under `/api/v4`).
  Scoped labels such as `afkd::ready` are legal GitLab label names and work as
  the `source_label`.
- **GitHub** — the addressing key is **`repo`** (`"owner/name"`). The instance
  key is **`host`** (`"https://github.com"` → `api.github.com` for cloud, or a
  GHES base resolving to `https://<host>/api/v3`).

This exact split — GitLab `project`/`base_url` vs. GitHub `repo`/`host` — is the
one per-vendor structural difference the task names, so the literal key names are
pinned here.

```text
# ── GitLab ──  illustrative only — NOT a grammar addition
service ship_gitlab_issues {
  root "/home/user/Projects/acme"

  trigger gitlab {
    base_url      "https://gitlab.com"    # or a self-managed host; API under /api/v4
    project       "acme/widgets"          # path-with-namespace, or a numeric id
    token         "REPLACE_ME"            # → PRIVATE-TOKEN / Bearer; redacted in Debug
    source_label  "afkd::ready"           # eligibility gate (scoped labels are legal)
    max_attempts  3
    poll_interval 30s

    on_start  { assign_me; label_add "afkd::claimed" }   # reflect the claim
    on_finish { close }                                  # state_event=close
    on_fail   { label_remove "afkd::claimed"; unassign }  # release for a human
  }

  on_trigger { run_workflow ship_task }
}
```

```text
# ── GitHub ──  illustrative only — NOT a grammar addition
service ship_github_issues {
  root "/home/user/Projects/acme"

  trigger github {
    host          "https://github.com"    # or a GHES base → /api/v3
    repo          "acme/widgets"          # owner/name
    token         "REPLACE_ME"            # → Authorization: Bearer; redacted in Debug
    source_label  "afkd/ready"
    max_attempts  3
    poll_interval 30s

    on_start  { assign_me; label_add "afkd/claimed" }
    on_finish { close }                                  # state=closed
    on_fail   { label_remove "afkd/claimed"; unassign }
  }

  on_trigger { run_workflow ship_task }
}
```

The MR/PR-review triggers take the same block with `author_me` in place of
`source_label` and no `on_finish { close }` (a human merging the MR/PR ends the
loop), exactly as `trigger gitea_pr_review { … }` does in ADR-0031.

As ADR-0031 stressed: `on_start`'s `assign_me`/`label_add` **reflect** the
claim's status; they are **not** the concurrency primitive. The race-detecting
claim write runs **inside the drive loop before `on_start` fires**, as in
`crates/gitea/src/trigger_issue.rs`.

> **Revision — the claim is the `[afkd-claim]` comment marker, not the native
> assignee.** This ADR inherited ADR-0031's Option A (claim by adding the bot as
> assignee, add the claim label, re-read, and ask "am I assigned, and is nobody
> else?"), and inherited its false pro with it: the vendors do serialize assignee
> writes server-side, but a serialized *write* does not make a **read-then-decide**
> atomic. GitHub's assignee write is *additive*, so it could not double-claim (a
> replace-set write, as GitLab's `assignee_ids` `PUT` is, can: each instance
> re-reads only itself and both start a run) — but the same stale read produced two
> faults of its own even so. Two instances that both add
> themselves each see `[A, B]`, each count the other a rival, both release, and
> **nobody** takes the unit that poll. And the predicate cannot tell an afkd rival
> from a **human**: a unit carrying the source label and assigned to a person was
> added-to, judged lost, released — every poll, forever, silently. The label beside
> it could never be the guard either, by ADR-0031's own argument: a label write is
> unconditional, so two instances would both add it and neither would notice.
>
> The claim is therefore the marker, exactly as at Gitea and Trello: post
> `[afkd-claim] owner=<identity>` into the unit's append-only comment log
> (`POST …/issues/{n}/comments`), settle, re-read (`GET …/issues/{n}/comments`),
> and win iff a **pure function of that shared list** names you — the unique
> minimum under the total order `(created_at, comment id)`, among claims still
> within the claim lifetime. Both contenders compute the same answer from the same
> list, which is the whole safety argument; the id tie-break is what makes
> second-granular post times a total order rather than a mutual back-off. The
> decision is vendor-blind and lives in `afkd_forge::claim`. Every non-winning exit
> — a stop during the settle, a failed re-read, a stop at the commit point, a lost
> race — and every run end deletes the marker again (the repo-scoped
> `DELETE …/issues/comments/{id}`), so a marker never outlives the attempt that
> posted it.
>
> The assignee and the `afkd/claimed` label keep the role this ADR's DSL sketch
> always gave them — **visible status**, written *after* the claim is decided — and
> `afkd/claimed` additionally remains the re-pick gate (a unit carrying it is never
> re-picked), which is why the trigger adds it itself rather than trusting an
> `on_claim` list to spell it. Because nothing reads the assignee set to decide a
> claim any more, **a human assignee is not a rival**: the only thing that can beat
> afkd to a unit is another afkd marker. Releasing stays self-scoped —
> `DELETE …/issues/{n}/assignees` with the bot alone — so it never clears an
> assignment afkd did not make. Crash recovery is the claim journal's job
> (ADR-0059): the in-flight key is `<location>#<number>#<marker-id>`, so the startup
> reaper deletes a crashed run's marker rather than leaving it to block the unit
> until it ages out — while the agent-session thread (ADR-0067) stays the stable
> `<location>#<number>`, so a session resumes per unit, not per claim.
>
> **GitLab's own reversal, and where its shapes differ.** At GitLab the failure was
> the worse of the two: `assignee_ids` is a **replace-set** `PUT`, so two instances
> could each clobber the other's write, each re-read only itself, and **both** start
> a run on the same unit — a genuine double-claim, not merely the mutual back-off
> GitHub's additive write produced. Interleaved the other way it starved instead,
> and the losing pair's release wiped the winner's claim with it. The marker rides
> `POST …/projects/:id/{issues,merge_requests}/:iid/notes` and is re-read from the
> same path — routed by item kind, as every GitLab item write is — and released by
> the **item-scoped** `DELETE …/{issues,merge_requests}/:iid/notes/:note_id`, which
> is the one path shape that diverges from Gitea's and GitHub's repo-scoped comment
> delete. The status label is the scoped `afkd::claimed`. And because GitLab has
> **no self-scoped assignee verb** — one replacing `PUT` is all there is —
> `assign_me` and `unassign` became read-modify-write over the assignee set, so
> neither evicts a human the way the old claim and its wholesale
> `assignee_ids: []` release did. That read-modify-write is itself racy between two
> writers; it is *status*, not the lock, which is exactly the trade Gitea made for
> the same reason.

---

## Lifecycle actions per vendor's API (cited)

The same lifecycle verbs map onto each API. Endpoints cited to the vendors'
docs; **behaviour not tested** (see Investigation basis).

- **GitLab** ([docs.gitlab.com](https://docs.gitlab.com), REST `/api/v4`):
  issues at `/projects/:id/issues/:iid`; assignee via the `assignee_ids`
  field, labels via `add_labels` / `remove_labels`, state via
  `state_event=close` (all on `PUT /projects/:id/issues/:iid`); comments
  (notes) via `POST/GET /projects/:id/issues/:iid/notes`. MRs at
  `/projects/:id/merge_requests/:iid`; review discussions are **resolvable via
  REST** — `PUT /projects/:id/merge_requests/:iid/discussions/:discussion_id?resolved=true`.
  The `:id` is the project id-or-URL-encoded-path; `:iid` is the per-project
  internal id (the natural work-unit id, GitLab's analogue of Gitea's
  `{index}`).
- **GitHub** ([docs.github.com](https://docs.github.com), REST `/repos/{owner}/{repo}`):
  assignees via `POST …/issues/{n}/assignees` (and `DELETE` to remove); labels
  via `POST …/issues/{n}/labels` / `DELETE …/issues/{n}/labels/{name}`; state via
  `PATCH …/issues/{n}` with `state=closed`; comments via
  `GET/POST …/issues/{n}/comments`. PRs at `…/pulls/{n}` (a PR **is** an issue
  for comment/label/assignee purposes, as in Gitea). **Thread resolution has no
  REST equivalent** — it is available **only** through the GraphQL
  `resolveReviewThread` mutation.

The `{n}` / `:iid` per-project unit id threads into the run env and
`$AFKD_SCRATCH_DIR` exactly as gitea threads its issue number and Trello threads
`TRELLO_CARD_ID`.

---

## Auth, cloud-vs-self-hosted, and API vocabulary

### Auth baseline

Mirror gitea's single **env-merged PAT**, held by the vendor crate and redacted
in `Debug` as `<set>`/`<unset>` (the `GiteaConfig` hand-written `Debug`). Header
shapes differ:

- **GitLab** — `PRIVATE-TOKEN: <token>` (also accepts
  `Authorization: Bearer <token>`). Personal, project, and group access tokens
  all present as this header; the crate need not distinguish them.
- **GitHub** — `Authorization: Bearer <token>` (classic and fine-grained PATs;
  a GitHub App **installation token** presents the same way once minted).

**App-based / short-lived-token auth is deferred** as an open question (see
Deferred) — the baseline is one long-lived PAT per trigger, env-merged into the
worker child as `GITLAB_TOKEN` / `GITHUB_TOKEN` (alongside the base-url/host,
project/repo, and unit id), and **never named by the engine**.

### Cloud vs. self-hosted

The `base_url` (GitLab) / `host` (GitHub) key is the **one structural knob** each
vendor needs to span cloud and self-hosted: `"https://gitlab.com"` vs. a
self-managed GitLab host (both under `/api/v4`), and `"https://github.com"`
(→ `api.github.com`) vs. a GHES base that resolves the API under `/api/v3`. No
other config distinguishes cloud from self-hosted.

### Vocabulary that leaks into config

The differences that a shared seam could not hide, and the reason the seam is
per-vendor (tying back to the shared-vs-parallel decision):

- **work unit** — GitLab **MR** vs. GitHub **PR** (vs. Gitea's PR-as-issue).
- **addressing** — GitLab **project id/path** vs. GitHub **owner/repo**.
- **comments** — GitLab **notes/discussions** vs. GitHub **issue comments /
  review comments** (vs. Gitea's issue-comments path).
- **resolve-conversation** — GitLab **REST-resolvable**, GitHub **GraphQL-only**,
  Gitea **none** — three mechanisms for one idea.

### Watermark for the review loop

The safe default is gitea's scheme (ADR-0031): a **reply comment** plus an
`updated_at` **high-water mark** — human feedback newer than the bot's last
marker re-arms the MR/PR; nothing newer leaves it idle. Per-vendor **thread
resolution as the marker** (GitLab via REST, GitHub via GraphQL
`resolveReviewThread`) is a genuine enhancement over Gitea's no-resolve-API
constraint, but it is **noted and deferred**, not baked into the baseline, so the
first implementation is uniform across all three vendors.

---

## Registration and validation, parallel to gitea

The eventual wiring copies `crates/gitea` seam-for-seam (described, not built):

- **`reject_unknown` allow-lists per kind.** An `ALLOWED_ISSUE_KEYS` /
  `ALLOWED_PR_KEYS` analogue per vendor, the review kind **dropping**
  `source_label` and **adding** `author_me` — the exact split
  `crates/gitea/src/settings.rs` uses.
- **`issue_config` / `pr_review_config` analogues** per vendor, each validating a
  `SettingsTree` into a **key-blind config struct** (a `GiteaConfig` analogue)
  with a **hand-written redacting `Debug`**, reusing the `LifecycleAction` enum's
  shape (`AssignMe` / `Unassign` / `Close` / `LabelAdd` / `LabelRemove`).
- **Trigger-kind tokens** (`gitlab` / `gitlab_mr_review`, `github` /
  `github_pr_review`) and **factory wiring in `afkd-app`** next to gitea — the
  `triggers.insert(KIND, factory)` map plus a `*_trigger_factory` per kind in
  `crates/app/src/lib.rs`, mirroring `gitea_issue_trigger_factory` /
  `gitea_pr_review_trigger_factory`. Named as future wiring; **no registration is
  added here.**

Provider SoC (ADR-0006) holds: GitLab/GitHub vocabulary lives only in the future
`crates/gitlab` / `crates/github`; `engine`/`config` name no endpoint, label, or
token type. The no-overlap single-slot fire discipline (ADR-0016 §4) applies for
free, since it lives in the shared drive machinery, not the provider.

---

## Red-first TDD plan (prescribed for the implementer)

The implementation, when it happens, is written **test-first**, mirroring
`crates/gitea`'s style (`trigger_issue.rs`'s `#[cfg(test)]` module drives an
in-memory `MockClient` and a fake clock — **no network**):

- **A fakeable forge seam per vendor** — a `GitlabClient` / `GithubClient` trait
  (the `GiteaClient` analogue) over plain value types, with an in-memory
  `MockClient` that records `Action`s and returns scripted lists.
- **Table-driven, no-network trigger tests written before the real HTTP client** —
  assert claim, eligibility (source label / `author_me`), panic-swallow keeping the
  poll loop alive, and the review-loop watermark against a scripted client, exactly
  as gitea's tests do. The real HTTP `GitlabClient` /
  `GithubClient` is written **last**, behind the trait the tests already pin.

This was a **prescription in prose**; the test files landed later, following it.

---

## Decision Outcome

- **Three parallel vendor providers**, not a shared forge abstraction — GitLab
  and GitHub each become a future crate (`crates/gitlab`, `crates/github`)
  alongside `crates/gitea`, behind the **unchanged** `Trigger` seam. *Deciding
  driver:* ADR-0006's vendor-blind core never sees a forge trait, while the three
  forges diverge exactly on resolve-conversation, work-unit vocabulary, and
  addressing — so a shared seam would be a leaky lowest-common-denominator, and
  keeping each vendor's quirks local is the SoC the architecture already buys.
- **Two triggers per vendor** — an intake trigger (`gitlab` / `github`) and an
  MR/PR-review trigger (`gitlab_mr_review` / `github_pr_review`), each claiming
  via the forge's **native assignee + claim label** gated by a source label (or
  `author_me` for review). (The in-flight `HashSet` + `SlotGuard` per-service
  concurrency this originally carried was since removed — each trigger runs one unit
  at a time. The native-assignee claim was since **reversed** to the `[afkd-claim]`
  comment marker — see the revision above; the assignee and label became the status
  it shows.) *Deciding driver:* architectural consistency with the gitea seam and
  the host/poll model.
- **A uniform baseline, per-vendor enhancements deferred** — one env-merged PAT
  redacted in `Debug`; `base_url`/`host` spanning cloud and self-hosted; the
  reply-comment + `updated_at` watermark, with GitLab-REST / GitHub-GraphQL
  thread resolution deferred. *Deciding driver:* minimal surface area and a first
  implementation uniform across all three forges.

This record settled the design; the implementation — crate, skill, script,
config, and test — landed in follow-up commits.

---

## Consequences

- **Consistent with the Gitea precedent.** GitLab and GitHub slot into the same
  trigger-plus-skill shape, behind the unchanged `Trigger`/`drive` seam and the
  provider SoC; nothing in `engine`/`config` learns a GitLab or GitHub word.
- **Duplication is accepted, extraction deferred.** Three near-identical
  providers repeat the claim/poll/`SlotGuard` scaffolding. The ADR accepts that
  cost now and flags a future **plumbing** extraction (drive-loop mechanics, not
  a domain trait) as the way to remove it without a shared forge seam.
- **Implementation cost, when it happens:** two new provider crates
  (`crates/gitlab`, `crates/github`), **two** trigger kinds each sharing one
  `client`/`settings` + `MockClient`, **four** factory registrations in
  `afkd-app`, and **four** bundled write-back skills (`gitlab/…`, `github/…`
  comment + MR/PR). No change to the `Trigger` trait, the lifecycle, shutdown, or
  any existing trigger.
- **A real API asymmetry shapes the watermark.** Resolve-conversation is REST on
  GitLab, GraphQL-only on GitHub, and absent on Gitea; the baseline uses the
  reply-comment + timestamp scheme for all three and defers thread resolution
  per vendor.
- **Surface cited, behaviour not tested.** Every cited endpoint comes from
  published docs; no authenticated write/claim race was run. Concurrency and auth
  semantics are reasoned, not tested.
- **Version-drift caveat.** GitLab `/api/v4`, GitHub REST `v3`, and the GitHub
  GraphQL schema can shift; the *decisions* are independent of any single path,
  but the implementer **must re-verify every cited endpoint** against the target
  instance's API version at implementation time.

---

## Deferred / open questions

- **Webhooks** as a low-latency layer over the same claim/reconcile logic —
  needs the inbound-listener seam afkd does not have (deferred by ADR-0016/0031);
  revisit if poll latency hurts.
- **App / short-lived-token auth** — GitHub App installation tokens and GitLab
  project/group tokens with rotation; the baseline is one long-lived PAT per
  trigger.
- **A shared drive-loop helper** — extract the in-flight `HashSet` + `SlotGuard`
  + poll cadence into common plumbing (share mechanics, **not** vendor
  vocabulary), if the three-provider duplication proves worth it.
- **Per-vendor thread-resolution watermark** — GitLab REST discussion resolution
  and GitHub GraphQL `resolveReviewThread` as the "addressed" marker, replacing
  the reply-comment + timestamp scheme.
- **Write-back skill authoring** — the `gitlab/…` and `github/…` comment and
  MR/PR skills (SKILL.md + helpers per ADR-0017/0021), referenced here by analogy
  and left to the implementation.
- **Exact claim/source label names** (`afkd::ready`/`afkd::claimed` for GitLab's
  scoped labels, `afkd/ready`/`afkd/claimed` for GitHub) and the stale-claim
  recovery policy (human-only vs. a TTL re-check).
