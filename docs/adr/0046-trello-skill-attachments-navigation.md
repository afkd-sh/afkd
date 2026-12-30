# ADR-0046 — Trello skill: attachments, board navigation, and a scratch-contract cleanup

Status: accepted; **implemented**. Additive — grows the bundled `trello` skill's
surface; names no Trello vocabulary in `engine`/`config`; changes no other ADR's
code.

**Builds on [ADR-0017](0017-skill-resolution-and-linking.md)** (skill resolution
and linking — the machinery that stages a `SKILL.md` + its helpers into the
worker's discovery dir and grants them read-only under sandbox),
**[ADR-0021](0021-skill-flatten-kebab-case.md)** (the kebab-case name flatten, so
the staged folder is `trello`), and **[ADR-0023](0023-conf-declared-env.md)** (how
`TRELLO_*` reaches the worker child through the env-merge path). It sits in the
same design-only work-source lineage as **[ADR-0031](0031-gitea-issue-trigger-and-pr-creation.md)**,
**[ADR-0041](0041-gitlab-and-github-triggers.md)**, and
**[ADR-0045](0045-jira-integration.md)** — with **one sharp difference from those
siblings** (below): where they record surface *cited to docs, behaviour not
tested*, this record's load-bearing API mechanics were **validated live** against
the real Trello API. This ADR **references** the records
above and modifies none of them; it **supersedes** exactly one thing — the
bundled `trello` skill's current "operate on (comment on) the active card"
framing — which it grows into a read/navigation + attachments surface. That skill
has since shipped under `skills/trello/`; this record captures the design it was
built to.

> **Investigation basis (inverted from the siblings).** ADR-0031/0041/0045 mark
> their API surface "cited to docs, **behaviour not tested**." Here the opposite
> holds: the upload path, the download OAuth-header gotcha, the comment-attachment
> equivalence, the already-exported `TRELLO_BOARD_ID`, and the harness `Read`
> render were each **exercised live** against the real Trello API. What is **not**
> yet built is the *full skill* — the seven helpers, the SKILL.md growth, and the
> e2e stub — which this record decides so an implementer builds against fact, not
> guesswork.

---

## Context

The bundled `trello` skill is today **comment-only**. Its `SKILL.md`
`allowed-tools` grants exactly two effective helpers —
`list_comments.py`/`post_comment.py` — and its description reads "Read and post
comments on the Trello card this run works on." A run therefore sees the card as
a comment thread and nothing else: it cannot list the board's other lists/cards,
and — the sharp gap — it cannot **see a screenshot** a human pasted into a comment
or **hand an artifact back** as an attachment. Trello's comment API is text-only,
so a comment-pasted image is invisible to a comment reader; the picture is a
**card attachment** (validated live, §E), reachable only through an
attachments surface the skill does not have.

This ADR grows the skill into a general **read / navigation + attachments**
surface: seven helpers spanning list/card/comment/attachment reads, an attachment
fetch, and comment/attachment writes. The governing constraint is ADR-0006's
separation of concerns, carried by the whole trello lineage: the core
(`afkd-engine`, `afkd-config`) stays **vendor-agnostic and key-blind**, and every
piece of Trello vocabulary — endpoints, the `TRELLO_*` env, the attachment
mechanics — lives in the **skill** (`skills/trello/`) plus `crates/trello`. The
decision also records two adjacent cleanups it is natural to settle alongside the
skill growth: a **redundant scratch-contract write** to drop, and a stale
`task.txt` reference to the brief (today `task/README.md`) in the agent prompts to fix.

## Decision Drivers

- **Architectural consistency.** Reuse the ADR-0017/0021 skill machinery (stage a
  `SKILL.md` + flat, stdlib-only Python helpers, linked into the discovery dir),
  the ADR-0023 env-merge path that already carries `TRELLO_*`, and the
  `TRELLO_API_BASE` loopback test seam every helper honours — a new helper must
  look like `post_comment.py`, not a special case.
- **Security-relevant blast radius.** The overridable `--card`/`--board` reach any
  board or card the **account-wide** token can — a security fact that belongs on a
  record, not buried in a helper's `--help`. That, more than the mechanics, is why
  an ADR is the right vehicle.
- **Ground the implementer in validated fact.** The download path has a non-obvious
  OAuth-header gotcha (§E); capturing the five findings *as validated live* keeps
  the eventual implementation from re-deriving — or mis-guessing — them.
- **Minimal new surface.** Grow the existing skill and reuse existing seams; add
  no engine/config/DSL surface, no new `HostRequirement`, no non-stdlib dependency.

---

## Decision §A — the seven helpers, arguments, and the override model

The skill grows from two effective helpers to **seven**. Each is a flat,
stdlib-only Python script taking its path on the command line
(`CLAUDE_PLUGIN_ROOT` is not exported into Bash subprocesses, ADR-0017), reading
credentials and locators from the env afkd merged (ADR-0023), and honouring the
`TRELLO_API_BASE` loopback seam.

| Helper | Signature | Direction | Argument rule |
|--------|-----------|-----------|---------------|
| `list_lists.py` | `list_lists.py [--board <id>]` | read / navigate | board optional (defaults to `$TRELLO_BOARD_ID`) |
| `list_cards.py` | `list_cards.py <list-id>` | read / navigate | **list id required — no default** (a board has many lists; there is no single "active list") |
| `list_comments.py` | `list_comments.py [--card <id>]` | read | existing; **gains `--card`** |
| `list_attachments.py` | `list_attachments.py [--card <id>]` | read | **new**; surfaces each attachment's `id` / `name` / `mimeType` / `bytes` |
| `fetch_attachment.py` | `fetch_attachment.py <att-id> [--card <id>]` | read | **new**; att-id required; **singular** — one attachment per call |
| `post_comment.py` | `post_comment.py [--card <id>]` | write | existing; **gains `--card`** |
| `post_attachment.py` | `post_attachment.py <path> [--name N] [--card <id>]` | write | **new**; path required; optional display `--name` |

**The uniform override model — holds on *every* helper:**

- **card** = `--card` **>** `$TRELLO_CARD_ID` (the active card the trigger set).
- **board** = `--board` **>** `$TRELLO_BOARD_ID` (the board the trigger exports).

There is **no scratch-file fallback** — the helpers are **env-only** (see §C,
which removes the file that fallback read). `list_cards.py` is the one helper with
a required positional and no env default: a list id has no per-run "active" value
the way a card does.

> **⚠ Blast-radius callout (security).** The Trello key/token afkd merges is
> **account-wide**, not scoped to the active board or card. So a `--card` or
> `--board` override can reach **any** board or card the account can read or
> write — not just the one this run was triggered on. This is intended (navigation
> and cross-board artifact posting are the point), but it is a real widening of
> the skill's reach and is recorded here deliberately: an override is as powerful
> as the token behind it.

### Considered options — one navigation surface vs. none

**Option A — keep comment-only, add nothing.** Rejected: it leaves the
screenshot-in-a-comment case unsolvable (the comment API is text-only) and blocks
any cross-list/board navigation a run legitimately needs.

**Option B — a single "do-everything" helper with a subcommand verb.** Rejected:
it breaks the one-glob-per-capability `allowed-tools` model (ADR-0017) that lets a
config author grant *just* reads or *just* the comment write; a monolith forces
all-or-nothing tool permission and buries the required-argument rules.

**Option C (chosen) — seven single-purpose helpers**, one `allowed-tools` glob
each, mirroring the existing `list_comments.py`/`post_comment.py` split. Each
capability is grantable independently, its arguments are self-evident, and the set
reads like the surrounding skill.

---

## Decision §B — helper design rationales

- **`fetch_attachment.py` is singular *by design*.** The bot calls it **N times**,
  once per attachment it decided (from `list_attachments.py`) it wants. A batch
  form is **rejected**: it would introduce partial-success error semantics
  (some downloads land, one 401s) that a per-call helper avoids — each call either
  succeeds and writes one file or exits non-zero and is surfaced as a blocker.
- **`post_attachment.py` accepts *any* path.** Path safety is the **sandbox's**
  job (ADR-0011/0015), not the helper's — the helper does not second-guess a path
  the sandbox already permitted. It carries a **10 MB client-side guard** (a
  friendly pre-flight size check, not a security boundary) and posts **no
  `[afkd-note]` marker**: attachments are not part of the comment/feedback delta
  the trigger watermarks (`[afkd-ran]`/`[afkd-note]`), so marking them would
  pollute the watermark accounting.
- **Helpers are on-demand skill actions, not pre-staged.** The Rust trigger does
  **not** download attachments or list boards in `prepare_scratch`; the agent
  invokes a helper when it decides it needs one. This keeps the trigger's scratch
  contract minimal (§C) and the skill's cost pay-per-use.
- **Downloads land in `$AFKD_SCRATCH_DIR/attachments/`**, and the harness then
  **`Read`s** the image to close the loop (the `Read` tool renders PNG/JPG
  visually — validated live, §E). `fetch_attachment.py` prints the written path so
  the agent knows what to `Read`.

---

## Decision §C — scratch-contract cleanup (drop the redundant `card/id` write)

The trigger today writes the bare card id **twice**: into the run env as
`TRELLO_CARD_ID` **and** into a scratch file `<scratch>/card/id`. **Drop the file
write.**

**Why it is redundant:** both copies are set from the **same** `card.id` in the
**same** `prepare_scratch` / env-merge path (`ENV_CARD_ID` is inserted from
`card.id`; `CARD_ID_FILE` is written from `card.id`), so they are always identical.
The file is a second copy of an env var the helpers already read — and with §A the
helpers go **env-only**, so nothing reads the file at all.

**Knock-ons (described by *what* they are — line numbers illustrative, they drift):**

- `create_dir_all(&card_dir)` collapses to `create_dir_all(&dir)` in
  `prepare_scratch` (~`crates/trello/src/trigger.rs:421-424`) — with no `card/id`
  file to write, there is no `card` sub-directory to create.
- Delete the `CARD_DIR` and `CARD_ID_FILE` constants (~`trigger.rs:69-71`).
- Delete the test assertion on that write, in
  `attempt_writes_task_text_and_card_id_and_env` (~`trigger.rs:1799`) — the test
  keeps asserting the brief's write and the `TRELLO_CARD_ID`/`TRELLO_BOARD_ID`
  env, and loses only the `<scratch>/card/id` read-back.

**Consequence for the helpers:** they become **env-only** — `--card` >
`$TRELLO_CARD_ID`, **no scratch fallback**. Today's `SKILL.md` documents a
`$AFKD_SCRATCH_DIR/card/id` fallback ("falling back to the card id under
`$AFKD_SCRATCH_DIR/card/id`"); that fallback **goes away** with the file.

---

## Decision §D — the `task.txt` prompt fix

The trigger writes the brief to the markdown file `TASK_FILE` names (~`trigger.rs:65`;
today `TASK_FILE = "task/README.md"`). But the agent prompt files still tell the agent
the task lives at `$AFKD_SCRATCH_DIR/task.txt` — a **stale extension** — at three
sites confirmed in-tree:

- `docs/agents/00-conventions.md:12`
- `docs/agents/10-interpret-build.md:4`
- `docs/agents/11-interpret-critique.md:5`

**Decided:** fix the three prompt sites to the `TASK_FILE` path; the spec is already right and
needs no change. This ADR **names** the sites and the fix; it does not perform it.

---

## §E — Empirical findings (all five **validated live**)

Each of these was exercised against the real Trello API. They are **findings, not
guesses** — the distinction that inverts this record's investigation basis from ADR-0045's.

1. **Upload = query-string-cred multipart.** `POST /cards/{id}/attachments` as a
   **multipart** body with `key` and `token` in the **query string** returns
   **200** and a JSON object `{id, name, mimeType, bytes, url, isUpload}`. *→
   `post_attachment.py` builds a multipart body and puts the creds in the query.*

2. **Download gotcha — the attachment `url` needs an OAuth header.** The `url`
   returned by upload/listing does **not** accept query-string creds. The live
   contrast:

   | Auth on the attachment `url` | Result |
   |------------------------------|--------|
   | key/token in the **query string** | **401** |
   | no auth | **401** |
   | **OAuth header** `Authorization: OAuth oauth_consumer_key="…", oauth_token="…"` | **200** |

   *→ `fetch_attachment.py` **must send the OAuth `Authorization` header**, and its
   e2e **test stub asserts the header, not the query string** — the one place the
   two auth shapes diverge, so the test must pin the right one.*

3. **Comment attachments *are* card attachments.** The comments API is
   **text-only** — a screenshot pasted into a comment is stored as a **card
   attachment**, not part of the comment payload. So `list_attachments.py` (not
   `list_comments.py`) is what surfaces comment-pasted screenshots. This is why a
   comment-only skill cannot see an image a human dropped into the thread.

4. **`TRELLO_BOARD_ID` is already exported.** The trigger already merges the board
   id into the run env as `ENV_BOARD_ID = "TRELLO_BOARD_ID"` (~`trigger.rs:81`,
   inserted ~`trigger.rs:154`). So `list_lists.py` has a **free default board** —
   no new export is needed for board navigation.

5. **The harness `Read` tool renders PNG/JPG visually.** After
   `fetch_attachment.py` writes an image to `$AFKD_SCRATCH_DIR/attachments/`, the
   agent `Read`s it and **sees** it — closing the fetch loop (§B). This is what
   makes the whole download path useful to a vision-capable run.

---

## §F — Supporting-changes list (the *shape* of the future implementation)

Named here as the shape the follow-up implementation takes, **not** work this
record performs:

- **`SKILL.md`** gains **navigation** and **attachment** sections (parallel to its
  current read/post-comment sections); its `allowed-tools` grows from the current
  **two effective helper globs** (`list_comments.py`/`post_comment.py`) to **seven**
  — one glob per helper; and its **description widens** from "Read and post
  comments on the Trello card this run works on" to the read/navigation +
  attachments surface. The `$AFKD_SCRATCH_DIR/card/id` fallback sentence is removed
  (§C).
- **`crates/cli/tests/e2e_skills.rs`** learns **three** capabilities in its
  loopback stub: **multipart `POST`** (asserting the **file bytes** in the
  multipart body, the way the telegram `send_file` test already asserts a
  multipart body — `telegram_send_file_posts_to_the_bot_api`), **attachment
  listing**, and **header-authed download** (the stub asserts the **OAuth header**,
  per finding 2, not the query string).
- **Carried conventions**, restated so the implementer keeps them: **stdlib only**
  (no `curl`, no `requests`; ADR-0044's stdlib-only policy); the **token is never
  echoed**; a **non-zero exit is surfaced as a blocker** (never retried blindly);
  and the **`TRELLO_API_BASE` test seam is honoured on every helper** so the e2e
  stub needs no network.

---

## Decision §G — checklists: brief-fold + read/tick helpers

The same family as attachments/navigation, and the same governing constraint
(vendor vocabulary stays in the skill + `crates/trello`): a card's **acceptance
checklist** is invisible to the run and untouchable by it. This decision closes
that loop in two halves that land together.

- **Brief-fold (surface).** The trigger's card fetch pulls each checklist + its
  items + per-item complete state into the `Card` (nested
  `checklists=all&checkItems=all` on the existing cards fetch — one call, no
  per-card fan-out), and `brief_text` renders a `## Checklists` section between the
  task text and the comment thread. Each checklist is a `### <name> (done/total)`
  header (counts computed locally from the parsed items), then one line per item:
  `- [x] <text> · id: <checkItemId>` / `- [ ] …`. The **`· id:` is load-bearing** —
  it is the handle the tick helper needs. An empty checklist keeps its `(0/0)`
  header with no item lines. A card with no checklists renders byte-for-byte as
  before (no section, no extra blank line).
- **Read helper.** `list_checklists.py [--card <id>]` re-reads current state on
  demand (the brief is the primary read path) via `GET /1/cards/{id}/checklists`,
  printing each checklist grouped with one line per item carrying the checkItemId
  and its `[x]`/`[ ]` state.
- **Tick helper.** `check_item.py <checkItemId> [--uncheck] [--card <id>]` flips one
  item's state via `PUT /1/cards/{card}/checkItem/{item}?state=complete|incomplete`.
  Idempotent by construction — no pre-read, no no-op special-case; a repeat
  identical PUT just returns 2xx.

Both helpers follow the §A conventions exactly: stdlib-only, env-derived
card+creds, `--card` override with **no scratch fallback**, the `TRELLO_API_BASE`
loopback seam, non-zero exit on failure, token never printed. The **account-wide
blast radius** of §A holds: a `check_item.py --card` can tick items on any card the
token reaches.

**afkd does not auto-tick.** The trigger only *reads* checklists to render them;
ticking is the **agent's** act via the skill, and only for an item it has genuinely
completed — the checklist is the card's acceptance contract, not a scratchpad. The
"done" judgement stays with the agent. Creating/deleting/renaming checklists or
items is out of scope; only reading and flipping an existing item's state.

## Decision Outcome

- **Grow the bundled `trello` skill to seven single-purpose, stdlib-only helpers**
  — `list_lists.py`, `list_cards.py` (list id **required**), `list_comments.py`,
  `list_attachments.py`, `fetch_attachment.py` (**singular**), `post_comment.py`,
  `post_attachment.py` — under one **uniform override model** (`--card` >
  `$TRELLO_CARD_ID`; `--board` > `$TRELLO_BOARD_ID`) with **no scratch fallback**,
  and with the **account-wide-token blast radius** recorded as an accepted
  widening. *Deciding driver:* it reuses the ADR-0017/0021/0023 skill machinery and
  the `TRELLO_API_BASE` seam, keeps the core vendor-agnostic, and closes the
  screenshot-in-a-comment gap the comment-only surface cannot.
- **Two adjacent cleanups, decided alongside:** drop the redundant `<scratch>/card/id`
  write (co-set with `TRELLO_CARD_ID` from the same `card.id`), collapsing
  `create_dir_all`, deleting the `CARD_DIR`/`CARD_ID_FILE` consts, the test read-back,
  and making the helpers env-only; and fix the stale `task.txt` reference to the brief
  at the three named prompt sites.
- **Grounded in findings validated live** (§E): query-string-cred multipart
  upload; the OAuth-header download gotcha with the 401/401/200 contrast; comment
  attachments = card attachments; `TRELLO_BOARD_ID` already exported; `Read`
  renders images. The *findings* were tested at authoring; the *full skill* landed later
  (`skills/trello/` now carries the helpers and `SKILL.md`).

This was a **decision, not an implementation** at authoring — no Python helper, `SKILL.md`,
`crates/trello` code, spec, prompt, or test landed with this record; the skill and its
tests followed later.

---

## Consequences

- **Accepted blast radius.** The overridable `--card`/`--board` reach anything the
  account-wide token can. Recorded and accepted as the cost of navigation and
  cross-board artifact posting; a config that wants to constrain a run grants only
  the read globs it needs (ADR-0017's per-glob `allowed-tools`).
- **The skill widens** from comment-only to read/navigation + attachments; the
  supersession is precisely that framing (Context/Builds-on), nothing in
  `engine`/`config`.
- **Small, self-contained cleanup.** The scratch-contract change is one collapsed
  `create_dir_all`, two deleted consts, one loosened test, and four spec lines; no
  behaviour a run depends on is lost, because `TRELLO_CARD_ID` already carries the
  id the file duplicated.
- **Findings validated live vs. full skill untested.** This record's mechanics are
  *tested* (the inverse of ADR-0031/0041/0045); what remains *untested* is the
  assembled skill — the helpers, SKILL.md growth, and e2e stub a follow-up change
  builds red-first. The distinction is deliberate and must not be softened to
  "reasoned/untested."
- **Line numbers are illustrative.** Every `trigger.rs` / prompt / spec line number
  here is a pointer that drifts as the tree edits; the changes are described by
  *what* they are, so the record does not rot on the next edit.

---

## Deferred / open questions

- **Batch attachment fetch** — rejected for the baseline (§B, to avoid
  partial-success semantics), noted as **revisitable** if a run routinely wants
  every attachment at once and the per-call cost hurts.
- **The pip/venv escape hatch is *not* in play** — helpers stay **stdlib-only**
  (ADR-0044), so the multipart/OAuth work is done with `urllib`/`email`/`http`
  from the standard library, no `requests`.
- **Per-helper pagination defaults** (e.g. `list_cards.py` / `list_comments.py`
  `--limit` and any cursor handling) are left to the implementer, mirroring the
  existing `list_comments.py --limit` default of 50.
- **`post_attachment.py` MIME/type inference** beyond the display `--name` is left
  to the implementer (Trello infers `mimeType` server-side on upload — finding 1).

---

## Appendix — illustrative sketches (not runnable)

Fenced as **illustrative** — request shapes and an end-to-end narrative, not
authored files — matching how ADR-0045 fences its sketches.

**Worked end-to-end example** — fetch a comment-pasted screenshot, `Read` it,
post an artifact back:

```text
# 1. A human pasted a screenshot into a comment. It is a CARD attachment (finding 3),
#    not comment text, so list the attachments (card = $TRELLO_CARD_ID default):
!`"${CLAUDE_PLUGIN_ROOT}/skills/trello/list_attachments.py"`
#    → [{ id: "att-abc", name: "bug.png", mimeType: "image/png", bytes: 40213 }, …]

# 2. Fetch that one attachment (singular; att-id required). It lands under
#    $AFKD_SCRATCH_DIR/attachments/ and the helper prints the written path:
!`"${CLAUDE_PLUGIN_ROOT}/skills/trello/fetch_attachment.py" att-abc`
#    → wrote $AFKD_SCRATCH_DIR/attachments/bug.png

# 3. The harness Read tool renders the PNG visually (finding 5) — the agent SEES it:
#    Read  $AFKD_SCRATCH_DIR/attachments/bug.png

# 4. The agent works, produces an artifact (e.g. a rendered diff image), and posts
#    it back as a card attachment (any path; the sandbox owns path safety):
!`"${CLAUDE_PLUGIN_ROOT}/skills/trello/post_attachment.py" "$AFKD_SCRATCH_DIR/out/fix.png" --name "proposed fix"`

# 5. …and replies on the card that the round is done (the comment carries [afkd-note];
#    the attachment in step 4 does NOT — attachments are not the watermark delta):
!`"${CLAUDE_PLUGIN_ROOT}/skills/trello/post_comment.py" "Fixed; see attached proposed fix."`
```

**Upload request shape** (finding 1 — creds in the query string, multipart body):

```text
POST /1/cards/{card-id}/attachments?key={TRELLO_API_KEY}&token={TRELLO_TOKEN}
Content-Type: multipart/form-data; boundary=…
  file=<bytes>            # the attachment payload
  name=<optional label>   # --name, if given
# → 200 { "id": …, "name": …, "mimeType": …, "bytes": …, "url": …, "isUpload": true }
```

**Download request shape** (finding 2 — the OAuth **header**, not the query):

```text
GET  <attachment.url>
Authorization: OAuth oauth_consumer_key="{TRELLO_API_KEY}", oauth_token="{TRELLO_TOKEN}"
# → 200 <bytes>          # query-string creds → 401; no auth → 401
```

The 401/401/200 contrast (finding 2) is the reason `fetch_attachment.py`'s e2e
stub asserts the **header** and not the query string: it is the single place the
upload and download auth shapes diverge.
