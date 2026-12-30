# ADR-0031 — Gitea integration: an issue trigger and PR creation

Status: accepted; **implemented**. Additive — a vendor
provider alongside `trello`; names no Gitea vocabulary in `engine`/`config`.
Rev. 2026-06-27: adds **Capability 3** (read PR feedback and iterate) and the
`gitea/commenting` skill.

**Builds on [ADR-0005](0005-agentic-runtime.md)** (the `Trigger`/`drive` seam and
the supervisor's one-thread-per-service drive loop), **[ADR-0006](0006-provider-architecture.md)**
(the vendor-agnostic, key-blind core with vendors plugged in behind it),
**[ADR-0016](0016-watch-daily-hourly-triggers.md)** (the host/poll model every
existing trigger follows and the no-overlap single-slot fire rule), and
**[ADR-0017](0017-skill-resolution-and-linking.md)** / **[ADR-0021](0021-skill-flatten-kebab-case.md)**
(skill resolution/linking and the kebab-case flatten) for the write-back path.
This record decides **how** afkd would integrate [Gitea](https://about.gitea.com)
for three capabilities — an **issue trigger**, **PR creation**, and **reading PR
feedback to iterate to merge** — so a later implementer executes a settled design
rather than improvising. It settled the design as prose and illustrative
sketches; the implementation — the `gitea` crate, skill, and config — landed in
follow-up commits.

afkd already integrates one external work source, Trello, through exactly these
two seams: a **trigger** (`trigger trello`,
`crates/trello/src/{trigger,client,board,settings}.rs`) that pulls cards in as
work units, and a **bundled skill** (`skills/trello/commenting/`: `SKILL.md`,
`post-comment.sh`, `list-comments.sh`) that writes back. The whole of this ADR is
"build the Gitea equivalents of those seams, by analogy, before writing any of
them" — one issue trigger, and bundled write-back skills (comment + PR), plus a
second trigger for the feedback loop Trello has no analogue for (Capability 3).

> **Basis.** The `/api/v1/…` surface cited here is that of Gitea's published
> OpenAPI spec, `swagger.v1.json` (Gitea 1.2x), cross-read with
> [docs.gitea.com](https://docs.gitea.com). The spec gives paths and payloads,
> not **behaviour**: the concurrency and auth semantics here are reasoned from
> it. Endpoint paths can drift across minor versions (see Consequences); the
> *decisions* are deliberately kept independent of any single path detail.

---

## Revision — 2026-07-10: the `gitea` skill can file a follow-up issue

Capability 2 lets an agent open a PR for the work it was given. It had no way to
record work it *found* and should **not** do there — an out-of-scope bug, a refactor
the change makes obvious. The agent's only outs were to derail onto it or bury it in
a comment. Trello's skill has carried the other half since ADR-0046 §A
(`create_card.py`, "the file-a-follow-up half"); Gitea now gets its analogue,
`skills/gitea/create_issue.py`, `POST`ing `/repos/{owner}/{repo}/issues`.

Two knobs decide the new issue's fate, and they fall out of Capability 1's
eligibility predicate rather than adding anything: the trigger already claims an
issue that is **assigned to the bot** *or* **carries the source label**, either one
alone. So `--assign-me` and `--label "afkd/ready"` each hand the issue straight back
to afkd, which starts a run on it at the next poll. With **neither** — the default —
the issue is filed inert, and a human decides when it gets worked. The skill's
`SKILL.md` binds the flags to an explicit human instruction to start the work now:
passing them speculatively enqueues autonomous work nobody asked for.

The **order of the three calls is the safety property**, not an implementation
detail. The issue is created bare, then labeled, then assigned — because assignment
alone enqueues it. A failed label add therefore exits before assigning, leaving an
open, inert issue for a human to triage rather than one afkd claims carrying the
wrong labels.

Two things were considered and rejected. Reading the label name from config (a
`followup_label` key exported to the child env, so nothing hardcodes `afkd/ready`)
would be the tighter design, but it needs a key on **both** trigger kinds — including
`gitea_pr_review`, whose allow-list deliberately rejects `source_label` — for a value
the agent can simply spell on the command line. It is worth revisiting when a service
whose `source_label` is not `afkd/ready` is bitten by the SKILL.md example. And a
`--repo` override was rejected outright: unlike Trello's account-wide token, which
makes `create_card.py`'s list id a real (accepted) widening, keeping the target bound
to `GITEA_REPO` means a run can only file work into the repo it was already in.

---

## Context

A service in afkd fires on exactly one `trigger` (ADR-0005). Today two vendor and
four core kinds exist: the core `interval`/`watch`/`daily`/`hourly` (ADR-0016) and
the vendor `trello`. A trigger answers one question — *when does this service
fire, and with what work unit?* — and Trello answers it by polling a board, claiming
a card, and driving it through `on_trigger` while reflecting progress back onto the
card (move lists, comment, mark complete). The card lifecycle write-back at
`on_start`/`on_finish`/`on_fail` is the trigger's own; the *agent's* write-back
(posting a comment mid-run) is a **skill**, not the trigger.

Gitea is a self-hosted Git forge with a first-class issue tracker and pull
requests, and a documented REST API. The question is how afkd would adopt it as a
work source the same way it adopted Trello: poll **issues** instead of cards, and
open a **pull request** instead of (only) commenting. Deciding this now — which
API surface, polling vs. webhooks, how a claim is held, and
what *form* PR creation takes — de-risks the eventual implementation and keeps it
faithful to the provider architecture (ADR-0006) instead of bolting Gitea onto
the engine.

The governing constraint is ADR-0006's SoC line: the core (`afkd-engine`,
`afkd-config`) must stay **vendor-agnostic and key-blind**. It names no Trello
vocabulary today and must name no Gitea vocabulary tomorrow; everything
Gitea-specific lives in a vendor crate behind the unchanged `Trigger` trait, and
credentials are held by the vendor, never by the engine.

---

## Decision Drivers

- **Architectural consistency.** Reuse the `Trigger::drive` seam (ADR-0005) and
  the provider SoC (ADR-0006) unchanged; a new vendor must look like `trello`, not
  like a special case.
- **Host/poll model.** Every existing trigger (`interval`, `trello`, `watch`,
  `daily`, `hourly`) is host-driven and poll-based (ADR-0016). afkd has **no
  inbound-listener seam**; introducing one is a far larger change than a poll loop.
- **Concurrency + crash recovery.** A claim must survive multiple afkd instances
  and a worker crash without stranding or double-claiming an issue. (At the time,
  a claim also respected an in-process concurrency ceiling; that per-service
  fan-out was since removed — a trigger now runs one unit at a time.)
- **Key-blind credential handling.** Token auth must be held by the vendor crate
  and redacted in `Debug`, exactly as `BoardConfig` does today (ADR-0006).
- **Reuse the established write-back pattern.** Prefer the skill machinery already
  in place (ADR-0017/0021) over new engine surface area.
- **Minimal new surface area** and **testability**: any new seam must be fakeable
  the way `crates/trello` fakes its client for unit tests.

---

## Capability 1 — Gitea issue trigger

Poll a repository (or org) for eligible issues, claim one, drive it through the
service's `on_trigger`, and reflect progress back. This mirrors the Trello trigger
(`crates/trello/src/trigger.rs`) but maps onto Gitea's richer native primitives.

### API surface (cited to docs.gitea.com)

The core `/api/v1/…` REST surface for the issue trigger and PR creation
([docs.gitea.com](https://docs.gitea.com), Swagger `/api/swagger`); Capability 3
adds the PR-review endpoints inline. This is **not exhaustive** — only the
endpoints these capabilities exercise:

- **List / filter issues** — `GET /repos/{owner}/{repo}/issues` with `state`
  (`open`/`closed`/`all`), `labels` (comma-separated names), `type=issues` (exclude
  PRs, which Gitea models as issues), and assignee/milestone filters; paginated via
  `page`/`limit`. Org-wide polling iterates the org's repos
  (`GET /orgs/{org}/repos`) and lists each.
- **Read / post comments** — `GET` and `POST
  /repos/{owner}/{repo}/issues/{index}/comments`.
- **Labels** — `GET /repos/{owner}/{repo}/labels`; **add** labels to an issue with
  `POST /repos/{owner}/{repo}/issues/{index}/labels`, and **remove one** with
  `DELETE /repos/{owner}/{repo}/issues/{index}/labels/{id}`. (The bare
  `DELETE …/issues/{index}/labels` clears *all* labels, so the `afkd/claimed`
  release must name the label id — a correction from the first draft, which cited
  the bare path for removal.)
- **Assignment + state** — `PATCH /repos/{owner}/{repo}/issues/{index}` carrying
  `assignees` and/or `state` (`open` → `closed`).

(`{index}` is the per-repo issue number, the natural work-unit id — Gitea's analogue
of the Trello `card.id` the trigger threads through as `TRELLO_CARD_ID`.)

### Token auth

A Gitea **personal access token** sent as `Authorization: token <PAT>` (Gitea also
accepts `?token=` and basic auth; the header is preferred). This parallels the
Trello `api_key`/`token` pair: the vendor crate holds it, merges it into the worker
child's environment as `GITEA_TOKEN` (alongside `GITEA_BASE_URL`, `GITEA_REPO`, and
the issue number) exactly as `trigger.rs` merges `ENV_API_KEY`/`ENV_TOKEN`/
`ENV_BOARD_ID`/`ENV_CARD_ID` into `creds_env`, and **the engine never names it**.
The settings struct gets a **hand-written `Debug`** that renders the token as
`<set>`/`<unset>`, exactly as `BoardConfig` in `crates/trello/src/settings.rs`
redacts `api_key`/`token` rather than deriving `Debug` and leaking them into a log.

### Considered options — polling vs. webhooks

**Option A — poll the issues API.** A `drive` loop that lists eligible issues every
`poll_interval`, claims one, runs it, repeats; identical in shape to
`IntervalTrigger` and the Trello trigger.

- **Pros:** zero new engine seam; reuses the monotonic `Clock::wait(stop)` for the
  interval and stop-responsiveness (ADR-0005); consistent with *every* existing
  trigger (ADR-0016); works behind NAT/firewall with no inbound port; trivially
  fakeable (a `MockClient` returning scripted issue lists, as `crates/trello` does).
- **Cons:** latency bounded by `poll_interval`; wasted requests on an idle repo
  (mitigated by `If-Modified-Since`/ETag and a sane default interval).

**Option B — Gitea webhooks.** Register a webhook
(`POST /repos/{owner}/{repo}/hooks`) so Gitea pushes `issues`/`issue_label` events
to afkd.

- **Pros:** near-instant; no idle polling.
- **Cons:** needs an **inbound HTTP listener** — a network seam afkd does not have
  and ADR-0006/0016 deliberately avoided; needs a reachable public URL, TLS, and
  signature verification (the `X-Gitea-Signature` HMAC); harder to fake
  deterministically; still needs a reconcile poll to catch missed deliveries, so
  it does not even remove the poll path. A large new surface for a latency win.

**Decision: poll (Option A).** Architectural consistency with every existing
trigger and the absence of any inbound-listener seam decide it. Webhooks are
deferred (see Deferred); if added later they would be an *optimization layer* over
the same claim/reconcile logic, not a replacement for it.

### Considered options — claiming / locking

> **Note (since this ADR was accepted):** per-service concurrency — the in-flight
> `HashSet` + `SlotGuard` fan-out ceiling and its DSL knob — was **removed**. A
> trigger now works **one unit at a time, to completion**, so the "ceiling" is
> structurally one. Only the in-process fan-out is gone. The historical prose is
> left below for context.

> **Revision — the decision below is reversed: the claim is Option B, the
> `[afkd-claim]` comment marker.** Option A's deciding pro was false. Gitea does
> serialize assignee writes server-side, but a serialized *write* does not make a
> **read-then-decide** atomic: two instances that each `PATCH` themselves in and
> then re-read can both see "me, and nobody else" and both start a run, or — with
> the other interleaving — both see the rival, both release, and wipe the winner's
> claim so nobody runs the issue. The label beside it can never be the guard
> either, by this ADR's own argument for Trello: a label write is unconditional, so
> two instances would both add it and neither would notice the other.
>
> The claim is therefore the marker: post `[afkd-claim] owner=<identity>` into the
> issue's append-only comment log, settle, re-read, and win iff a **pure function
> of that shared list** names you — the unique minimum under the total order
> `(created_at, comment id)`, among claims still within the claim lifetime. Both
> contenders compute the same answer from the same list, which is the whole safety
> argument; the id tie-break is what makes second-granular post times a total order
> rather than a mutual back-off. The decision itself is vendor-blind and lives in
> `afkd_forge::claim`, shared with Trello.
>
> The assignee and the `afkd/claimed` label keep the role this ADR always gave them
> in its DSL sketch — **visible status**, written *after* the claim is decided —
> and `afkd/claimed` additionally remains the re-pick gate (an issue carrying it is
> never re-picked), which is why the trigger adds it itself rather than trusting an
> `on_claim` list to spell it. The assignee verbs became self-scoped with the same
> change: `assign_me` unions the bot into the assignee set and `unassign` removes
> only the bot, so claiming never evicts a human and releasing never clears an
> assignment afkd did not make. Option A's "crash recovery is natural" is now the
> claim journal's job (ADR-0059): the in-flight key carries the marker id, so the
> startup reaper deletes a crashed run's marker rather than leaving it to block the
> issue until it ages out.

Trello has no atomic claim primitive: its lock is a **comment marker**
(`crates/trello/src/trigger.rs`: `CLAIM_MARKER = "[afkd-claim]"`, written then
re-read, with `wins_claim` breaking a same-second race by marker id) layered on the
**source-list discipline** (only cards in `pick_from` are eligible; a card already
moved to the in-progress list is never re-picked — see the
`a_card_only_in_the_in_progress_list_is_never_picked_up` test). The in-process
concurrency ceiling was enforced separately by an in-flight `HashSet` guarded by
a `SlotGuard` that frees the slot on normal return **and** on a caught panic (since
removed — see the note above).

Gitea offers richer **native** primitives — **assignee**, **labels**, and issue
**open/closed state** — that Trello lacks. So the claim is a genuine design choice,
not a port of the marker mechanism.

**Option A — native assignee + label claim.** Eligibility gate: issue is `open` and
carries a configured **source label** (e.g. `afkd/ready`), the analogue of Trello's
`pick_from` source list. To claim: `PATCH` the issue to add the instance as an
**assignee** and add an `afkd/claimed` (in-progress) label; the same `PATCH`
re-checks that no other assignee/claim landed first.

- **Pros (as argued at the time; the first is false — see the revision above):**
  Gitea serializes assignee/label writes **server-side**, so a
  re-read-after-write detects a lost race without Trello's same-second tie-break;
  the claim is **visible in the Gitea UI** (assigned + labelled), so a human sees
  what afkd is working; crash recovery is natural — a claimed-but-stale issue is
  left assigned/labelled for a human to un-label or re-open (mirroring "a card in
  the in-progress list is never picked up"); the source-label gate keeps it off the
  ready queue meanwhile.
- **Cons:** needs label-write permission on the repo; two requests to claim;
  defining the recovery policy (when is a claim "stale"?) is a judgement call left
  to the implementer (a TTL re-check, as Trello's `claim_lifetime` does, or
  human-only recovery).

**Option B — comment-marker claim (the Trello mechanism).** Post a `[afkd-claim]`
comment and re-read, exactly as `trigger.rs` does today.

- **Pros:** identical to proven Trello code; needs only comment permission.
- **Cons:** ignores Gitea's better primitives; invisible as a *status* (a buried
  comment, not an assignee/label); re-implements a same-second race tie-break that
  native serialization makes unnecessary.

**Decision (superseded — see the revision at the head of this section): native
assignee + claim label (Option A)**, with the source-label gate
for eligibility and the open/closed state as the lifecycle signal. The **in-process
concurrency ceiling followed `trigger.rs` unchanged** (an in-flight-set + slot-guard,
since removed — the loop is now strictly serial), regardless of how the cross-instance
claim is held. The comment-marker (Option B) is documented as a **fallback** for an
instance that can only write comments, not labels; the trade-off (no native claim
visibility) is then accepted explicitly.

### Mapping onto the `Trigger` seam / provider architecture

A future **`crates/gitea/`** vendor crate, parallel to `crates/trello/`, adopting
the same module split by analogy:

- `trigger.rs` — the `GiteaTrigger` implementing the **unchanged**
  `Trigger::drive(runner, clock, stop)` (ADR-0005); the poll loop, claim, env
  merge, and the in-flight `HashSet`/`SlotGuard` slot discipline.
- `client.rs` — the HTTP client over the `/api/v1` surface, with a `MockClient`
  for unit tests (as `crates/trello` fakes its client — no network in tests).
- `settings.rs` — the `reject_unknown` whitelist and a key-blind config struct
  with hand-written redacting `Debug` (as `BoardConfig`).
- registered in the trigger factory map in `afkd-app` next to `trello`
  (`crates/app/src/lib.rs`), with the kind string `gitea`.

Provider SoC (ADR-0006) holds: Gitea vocabulary lives only in `crates/gitea`; the
`engine`/`config` crates name no Gitea endpoint, label, or token type. The
no-overlap single-slot fire discipline (ADR-0016 §4) applies for free, since it
lives in the shared drive machinery, not the provider.

A **prose DSL sketch** (illustrative only — **not** a grammar addition):

```text
service ship_issues {
  root "/home/user/Projects/acme"

  trigger gitea {
    base_url      "https://gitea.example.com"
    repo          "acme/widgets"      # or `org "acme"` to poll every repo
    token         "REPLACE_ME"        # → Authorization: token …; redacted in Debug
    source_label  "afkd/ready"        # eligibility gate (cf. Trello `pick_from`)
    poll_interval 30s                  # a service works one issue at a time

    on_start  { assign_me; label_add "afkd/claimed" }   # reflect the claim's status
    on_finish { close }                                  # state → closed
    on_fail   { label_remove "afkd/claimed"; unassign }  # release for a human
  }

  on_trigger { run_workflow ship_task }
}
```

This parallels `trigger trello { … pick_from / poll_interval / on_start
/ on_finish / on_fail … }` (`examples/afkd.conf`) one-for-one; the lifecycle verbs
map Trello's list moves onto Gitea's native label/assign/state operations.

One subtlety the sketch must not obscure: `on_start`'s `assign_me`/`label_add`
**reflect** the claim's status (so a human/UI sees afkd is on it); they are *not*
the concurrency primitive. The race-detecting work — the assignee `PATCH` plus
re-read that decides who won — runs **inside the drive loop before `on_start`
fires**, exactly as the Trello trigger writes its `[afkd-claim]` marker in `drive`,
not in a lifecycle verb. A bare `label_add` could never serve as the guard: a label
write is unconditional, so two instances would both add it and neither would notice
the other.

---

## Capability 2 — PR creation

After the worker commits its work on a branch (in its worktree, ADR-0015/0019) and
pushes, *something* opens a pull request on Gitea linking back to the originating
issue. The question is the **form** that "something" takes.

### Branch push

The agent commits and `git push`es its branch from the worktree. Push auth uses the
same PAT over HTTPS (`https://<token>@gitea.example.com/owner/repo.git`, or an
existing git credential helper). No new seam — the engine already runs the worker
with git available; this is a `run_cmd`/skill step, not engine work.

### The create-PR endpoint (cited)

`POST /repos/{owner}/{repo}/pulls` with `head` (the pushed branch), `base` (the
target branch, e.g. `main`), `title`, and `body`
([docs.gitea.com](https://docs.gitea.com)). The response carries the new PR number.

### Auth and issue linking

The same PAT, supplied **via env merged into the run** — mirroring how the Trello
skill reads `TRELLO_*` from the env afkd already merged (`SKILL.md`): here
`GITEA_TOKEN`, `GITEA_BASE_URL`, `GITEA_REPO`, and the originating issue number.
The issue trigger of Capability 1 is the natural source of that number — it already
threads the work-unit id into the run env and `$AFKD_SCRATCH_DIR`, exactly as the
Trello trigger writes `TRELLO_CARD_ID` and `$AFKD_SCRATCH_DIR/card/id`. Linking the
PR back to its issue is then a **closing keyword** (`Closes #N`) in the PR `body`,
so merging the PR auto-closes the issue.

### Considered options — the form

**Option A — a bundled skill** (`gitea/pr`, kebab `gitea-pr` per ADR-0021), a
`SKILL.md` + helper script(s) resolved/linked per ADR-0017, exactly like
`skills/trello/commenting/`.

- **Pros:** reuses the skill resolution/linking machinery already in place
  (ADR-0017); keeps the engine vendor-agnostic (ADR-0006) — no new grammar, no new
  engine seam; discoverable contract (the `SKILL.md` tells the agent when/how to
  open a PR); token handling stays in one place (env-merged, read by the helper),
  matching how write-back is already done.
- **Cons:** one more bundled skill to maintain; relies on the agent choosing to
  invoke it (the same property `trello/commenting` already has).

**Option B — native engine support** (a new PR step/seam in the engine).

- **Pros:** deterministic — the engine opens the PR, not the agent.
- **Cons:** the engine gains **Gitea vocabulary** (a create-PR concept), violating
  ADR-0006's vendor-agnostic core; a heavier change (new seam, config grammar,
  tests) for something a skill does with no core change. Rejected.

**Option C — bare `run_cmd` / CLI** (the `tea` CLI, or raw `curl`/`git` in an
`on_trigger` step).

- **Pros:** no new code at all.
- **Cons:** no reuse and no discoverable contract; scatters token handling across
  each config that wants it; every user re-derives the endpoint and the
  `Closes #N` convention. Rejected as the *primary* mechanism (it remains available
  ad hoc, as `tea` is for a one-off).

**Decision: a bundled skill (Option A).** It is the established write-back pattern
(`trello/commenting`), reuses ADR-0017/0021 wholesale, keeps the core key-blind and
vendor-agnostic (ADR-0006), and needs no grammar or engine change — *why not native*
(engine gains vendor vocabulary; heavier) and *why not bare `run_cmd`* (no reuse,
scattered token handling, no contract) are stated above.

---

## Capability 3 — read PR feedback and iterate to merge

Opening the PR (Capability 2) is not the end of the work: a human reviews the
bot's PR and leaves comments, and **as long as it is the bot's own open PR, afkd
must keep checking it until it closes** — reading new comments, addressing them,
responding, and pushing a follow-up commit. This is two seams again, the same split
the ADR draws everywhere: a **bundled skill** for the agent's read/write of comments
(the missing Trello-parity piece), and a **second trigger** for the host-driven
"keep checking my own PRs" loop. The skill is *content*; "when does the service
re-fire on an open PR" is a trigger's question, and only a trigger can own it.

### The `gitea/commenting` skill (restores Trello parity)

`crates/trello`'s bundled skill is `skills/trello/commenting/` — `list-comments.sh`
(read) **and** `post-comment.sh` (write). Capability 2 ported Trello's *one* skill
into PR *creation* and silently dropped comment read/write; this restores it. A
`gitea/commenting` skill (kebab `gitea-commenting` per ADR-0021, `SKILL.md` +
`list-comments.sh` + `post-comment.sh`, resolved/linked per ADR-0017) over these
endpoints:

- **List** issue/PR comments — `GET /repos/{owner}/{repo}/issues/{index}/comments`
  (a PR *is* an issue, so its top-level discussion comments live on this path).
- **Post** a comment — `POST /repos/{owner}/{repo}/issues/{index}/comments`.

Auth/env are identical to `gitea/pr`: `GITEA_TOKEN`/`GITEA_BASE_URL`/`GITEA_REPO`
plus the issue/PR number, env-merged and read by the helper. This is the agent's
mid-run write-back that this ADR (§Context) always said belongs in a *skill*, not
the trigger — and it is the read/write primitive the iteration loop below builds on.

### The `gitea-pr-review` iteration trigger

"Keep checking until closed; on new comments, address, respond, push" is a
**poll-claim-drive loop over a different work unit** — an open PR — so it is a
second trigger kind in `crates/gitea`, not a skill. afkd's one-trigger-per-service
rule (ADR-0005) means the full loop is **two services**: the Capability-1 issue→PR
service, and a `gitea-pr-review` service watching the PRs the first one opens.

**Work unit & eligibility.** Poll `GET /repos/{owner}/{repo}/pulls?state=open`
(verified; query params `state`/`sort`/`direction`/`labels`/`page`/`limit`), keep
those **authored by the PAT's own user**, and treat a PR as eligible when it carries
**feedback newer than the bot's last action**. "Until closed" needs no special case
— a merged or closed PR leaves the `state=open` set and drops out, exactly as a
Trello card leaving `pick_from` is never re-picked.

**Review surface** (reading feedback spans two endpoint families):

- **Reviews** — `GET /repos/{owner}/{repo}/pulls/{index}/reviews`, and a review's
  inline comments at `GET /repos/{owner}/{repo}/pulls/{index}/reviews/{id}/comments`.
- **PR comments** — `GET /repos/{owner}/{repo}/pulls/{index}/comments` (inline code
  comments) and the issue-comments path above (general discussion).

**The watermark — how "already addressed" is tracked.** This is where the API
shapes the design. **Gitea exposes no resolve-conversation endpoint** —
confirmed absent from the OpenAPI spec and stated in
[go-gitea/gitea#17683](https://github.com/go-gitea/gitea/issues/17683) ("no
'Resolve conversation'… can't resolve conversations through the API"; review
*comments* likewise can't be replied-to or updated via the API, only via the web
UI). So **resolve-as-marker is not implementable** against current Gitea, and
per-thread reply-as-marker is unavailable too. The decided watermark is therefore:

- **Reply-as-marker via a top-level PR comment** — after a round, the bot `POST`s
  one `/issues/{index}/comments` comment ("addressed in `<sha>`: …"). This *is*
  API-supported, is human-visible, and is the very write `gitea/commenting` already
  does — so it needs no new mechanism.
- **Timestamp high-water mark** — eligibility compares each comment/review's
  `updated_at` against that marker comment (or the bot's last push time). Human
  feedback *after* the marker re-arms the PR; nothing newer leaves it idle.

Resolve-conversation as the marker is **deferred** to a Gitea version that exposes
the endpoint (a human can still resolve threads in the web UI meanwhile).

**Checking out the branch — no new worktree seam.** Capability 2's push left the
branch on the remote; the local worktree was **torn down** (ADR-0015: a worktree
"is torn down after its body runs, so work not written to the backing store is
discarded"). The iteration run needs **no** engine change to reconstruct it — the
agent simply **`git fetch`es and checks out the PR head branch through a
prompt/skill step** inside its fresh worktree, makes the fix, commits, and pushes
back to the same branch. The worktree backend already grants git access structurally
(ADR-0015 §5); afkd needs no "resume this PR's worktree" primitive, and the engine
stays vendor- and VCS-agnostic.

**Claim & concurrency — same as Capability 1.** PRs accept assignees and labels too,
so the native assignee + `afkd/claimed`-label claim from Capability 1 ports directly
onto the PR. (Capability 1's in-flight `HashSet` + `SlotGuard` fan-out was since
removed; both triggers now run one unit at a time — see the note above.)

A prose DSL sketch (illustrative only — **not** a grammar addition):

```text
service address_pr_feedback {
  root "/home/user/Projects/acme"

  trigger gitea_pr_review {
    base_url      "https://gitea.example.com"
    repo          "acme/widgets"
    token         "REPLACE_ME"          # → Authorization: token …; redacted in Debug
    author_me                           # only the bot's own PRs are eligible
    poll_interval 1m                     # a service works one PR at a time

    on_start { assign_me; label_add "afkd/claimed" }    # reflect the claim (race PATCH is in the drive loop)
    on_fail  { label_remove "afkd/claimed"; unassign }  # release for a human
    # no on_finish close — a human merging the PR closes it and ends the loop
  }

  on_trigger { run_workflow address_feedback }   # fetch+checkout branch → read comments → fix → reply → push
}
```

---

## Decision Outcome

- **Capability 1 — a polling Gitea issue trigger** in a new `crates/gitea/` vendor
  crate, behind the **unchanged** `Trigger` seam, claiming via **native assignee +
  an `afkd/claimed` label** gated by a configured source label. (The in-flight-set +
  `SlotGuard` per-service concurrency discipline this originally carried was since
  removed — the loop is strictly serial.) *Deciding
  driver:* architectural consistency with every existing poll-driven trigger and
  the absence of an inbound-listener seam (polling), plus Gitea's server-serialized
  native primitives making them a simpler, more visible, more robust claim than a
  ported comment marker.
- **Capability 2 — a bundled write-back skill** (`gitea/pr`) that pushes the branch
  and `POST`s `/repos/{owner}/{repo}/pulls`, authenticated by an env-merged PAT and
  linking back with `Closes #N`. *Deciding driver:* it reuses the skill
  machinery (ADR-0017/0021) and keeps the engine vendor-agnostic (ADR-0006), where
  native support would push Gitea vocabulary into the core and bare `run_cmd` would
  scatter token handling with no reusable contract.

- **Capability 3 — read PR feedback and iterate**, as two further seams: a bundled
  **`gitea/commenting`** skill (list/post issue+PR comments — restoring the Trello
  read/write parity Capability 2 had dropped), and a second **`gitea-pr-review`**
  trigger that polls the bot's own open PRs, claims one with unaddressed feedback,
  and drives a run that checks out the PR branch (a prompted `git fetch`/checkout —
  no engine seam), addresses the comments, replies, and pushes, looping until a
  human merges/closes the PR. *Deciding driver:* "keep checking my own PR until it
  closes" is a poll-claim-drive loop over a new work unit, which only a trigger can
  own; the **reply-as-marker + timestamp watermark** is forced by Gitea exposing
  **no resolve-conversation API** (verified), and the worktree is reconstructed from
  the remote branch by the agent, keeping the core VCS-agnostic (ADR-0015).

This record settled the design; the implementation — crate, skill, script,
config, and test — landed in follow-up commits.

---

## Consequences

- **Consistent with the Trello precedent.** Gitea slots into the same
  trigger-plus-skill shape, behind the unchanged `Trigger`/`drive` seam and the
  provider SoC; nothing in `engine`/`config` learns a Gitea word.
- **Better claim than Trello got.** Native assignee + label is visible in the Gitea
  UI and server-serialized, so it avoids the comment-marker same-second race the
  Trello code has to handle — at the cost of needing label-write permission.
- **Implementation cost, when it happens:** one new `crates/gitea/` provider crate
  holding **two** trigger kinds (`gitea` issue + `gitea_pr_review`) sharing one
  `client`/`settings` + `MockClient`, two factory registrations in `afkd-app`, and
  **two** bundled skills (`gitea/pr`, `gitea/commenting`). No change to the `Trigger`
  trait, the lifecycle, shutdown, or any existing trigger.
- **The paths come from the spec, the behaviour from reasoning.** Every cited path
  is the OpenAPI spec's (Gitea 1.2x); concurrency and auth semantics are reasoned
  from it.
- **A real API gap shaped a decision.** Gitea has **no resolve-conversation
  endpoint**, so the PR-iteration watermark uses a reply comment + timestamp rather
  than thread resolution — a constraint of the API itself.
- **Webhooks and native PR support are explicitly deferred** (see below), kept as
  additive future layers over this design.
- **Version-drift caveat.** Exact `/api/v1` paths, query params, and payloads can
  shift across Gitea versions; the *decisions* are independent of any single path.

---

## Deferred / open questions

- **Webhooks** as a low-latency layer over the same claim/reconcile logic — needs
  the inbound-listener seam afkd does not have; revisit if poll latency hurts.
- **Org-wide vs. single-repo polling at scale** — iterating an org's repos every
  interval may be costly for a large org; a per-repo service or a search-based
  filter may be needed.
- **Member/assignee filtering** — restricting the eligible set to issues assigned
  to (or unassigned by) a particular Gitea user.
- **Exact claim/source label names** (`afkd/ready`, `afkd/claimed`) and the
  stale-claim recovery policy (human-only vs. a TTL re-check like Trello's
  `claim_lifetime`).
- **The `tea` CLI** as an alternative push/PR path, if a deployment prefers it over
  the bundled skill's `curl`/API call.
- **Resolve-as-marker for PR feedback** — adopt thread resolution as the
  "addressed" watermark (replacing the reply-comment + timestamp scheme) once Gitea
  exposes a resolve-conversation API endpoint; none exists today (verified).
- **PR-review reply granularity** — the Gitea API cannot reply to or update an
  individual review comment (web-UI only); the bot responds with a top-level PR
  comment instead. Revisit if per-thread API replies land upstream.

---

## Amendment (2026-09-06) — the claim marker is renewed for the life of the run

The claim this ADR settled — an `[afkd-claim]` marker comment, decided by a pure
function over the thread ([ADR-0041](0041-gitlab-and-github-triggers.md) and
[ADR-0045](0045-jira-integration.md) point back here) — measured a rival's
liveness from **when its marker was posted**, against a fixed one-hour
`CLAIM_LIFETIME`. Nothing renewed it and nothing re-checked ownership, so a claim
died on a schedule while the run holding it was still working.

A run can legitimately outlive that hour: `max_attempts` attempts, each up to the
service's own `timeout`, plus up to three follow-up rounds against the *same* claim.
If a human then takes `afkd/claimed` off the issue mid-run, a sibling instance of the
same service reads the issue as free, wins the race against the aged marker, and
opens a duplicate pull request onto an issue the first run then closes.

**A claim is live for as long as the fire holding it is alive.** The fire renews its
own marker every `CLAIM_RENEW` (five minutes) by *editing* it — the body carries a
renewal counter, so the edit is real and the forge moves the comment's `updated_at`
— and `won_claim` measures liveness from that last renewal rather than from the
post. The post time still decides the **order** (an edit must never reshuffle who
spoke first); only the age moved. `CLAIM_LIFETIME` is unchanged at one hour and now
says one thing only: how long a **dead** run's marker keeps others out — twelve
missed renewals.

This lands on all four vendors and all seven claiming triggers, because there is one
claim decision beneath them: each client gains an edit verb beside its existing
comment delete, and `ForgeUnits::renew_claim` is called from the spine's `run_unit`
on a scoped thread that is stopped after the run's `catch_unwind` and before the
journal settles — so the renewal covers the terminal lifecycle too, and a panicking
fire still joins it.

Two things this deliberately does **not** change. `afkd/claimed` is still not
re-asserted mid-run: taking it off stays the operator's escape hatch, and the
renewed marker is what makes doing so safe rather than dangerous. And a fire that
loses its claim to twelve failed renewals can still close or comment on a unit
somebody else now holds — an ownership re-check before the terminal lifecycle is a
separate, smaller question.
