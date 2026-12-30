# ADR-0019 — The `.afkd/` runtime namespace

Status: accepted. Mixed shipping: the worktree-path change (§3) is a **migration of
shipped code** (the worktree adapter exists and currently writes a sibling directory);
the skill-staging consequence (§5) is **design** that lands with the
[ADR-0017](0017-skill-resolution-and-linking.md) revision. Neither breaks a config.

**Builds on [ADR-0005](0005-agentic-runtime.md)** (the per-run scratch area / the
`.afkd` scratch sugar), **[ADR-0015](0015-sandbox-scoping-and-worktree-union.md)**
(the worktree copy + its backing-store grant), and **[ADR-0017](0017-skill-resolution-and-linking.md)**
(skill resolution and linking — whose link model this ADR's invariant forces a revision
of). It introduces no new DSL surface, no new port, and no new vendor token.

Scope: pins a single cross-cutting invariant — *where afkd is allowed to write at
run time* — and applies it to the two features that touch the working tree: per-run
worktrees and skill staging. It is deliberately small and reusable: any future runtime
artifact inherits the same rule rather than re-deciding its location.

---

## 1. Context

`.afkd` had grown three unrelated meanings, only one of them deliberate:

- the **per-run scratch sugar** (`SCRATCH_SUGAR = ".afkd"`, ADR-0005 /
  `crates/engine/src/context.rs`) — afkd's own hidden per-run area;
- a **sibling** worktree store `.afkd-worktrees/<token>` (`WORKTREE_DIR` in
  `crates/system/src/worktree.rs`) — hyphenated, *outside* the `.afkd` namespace;
- a **committed-skills search root** `<service root>/.afkd/skills`, described in
  ADR-0017 §5 as "the project's own committed skills," plus a link step that symlinks
  resolved skills into the working tree's **`.claude/skills/`** (ADR-0017 §6).

Two smells fell out of that. First, the worktree store is an ignored runtime copy yet it
sits *beside* `.afkd`, not under it — an arbitrary inconsistency. Second, and worse,
afkd was set up to **write into the target repo on the project's behalf**: committed
content under `.afkd/skills`, and ephemeral symlinks into the repo's own `.claude/`
directory. afkd is a runner; the repository is not afkd's to mutate.

One rule resolves it: **`.afkd/` is afkd's runtime area, and
afkd writes its runtime artifacts there and nowhere else in the repo.**

---

## 2. Decision — `.afkd/` is afkd's runtime namespace; afkd writes nowhere else in the repo

At a service/repo root, **`.afkd/` is the hidden directory afkd owns for its own
run-time artifacts** — the per-run scratch area, per-run worktree copies, staged skills,
and any future runtime state. Two rules bound it:

1. **afkd writes its runtime artifacts only under `.afkd/`.** A single `.afkd/`
   line in the repo's ignore file therefore covers everything afkd produces; nothing
   afkd writes is ever a candidate for the repo's history.
2. **afkd never writes into the target repo's tracked tree, and in particular never
   symlinks or writes into a `.claude/` directory.** Writing into `.claude/` (the
   vendor's own config tree) is a smell: it mixes afkd's ephemeral artifacts with the
   project's committed vendor config, and it is invisible to the `.afkd/` ignore rule.

`.afkd/` is afkd's; the rest of the working tree — including `.claude/` and however
the project organizes its own skills — belongs to the project and is read-only to afkd
except where a step's semantics explicitly grant otherwise (e.g. the work a confined
agent does inside a worktree copy).

This is a **write-location** invariant only. It does not change what afkd *reads*
(see §4), the sandbox algebra (ADR-0011/0015), or any DSL keyword.

---

## 3. Decision — per-run worktree copies live at `.afkd/worktrees/<token>`

The worktree adapter's copy directory moves from the sibling `.afkd-worktrees/<token>`
to **`.afkd/worktrees/<token>`** — inside the namespace, consistent with the scratch
sugar. This is the `WORKTREE_DIR` constant in `crates/system/src/worktree.rs`; call sites
already reference the constant, so the spelling is isolated.

Nothing else about the worktree changes: the `-B` reset of a crashed run's branch, the
teardown, and especially the **backing-store grant** (ADR-0015 §6 — the read-write
commondir/gitdir with `hooks`/`config`/`config.worktree` carved read-only) are all
unchanged. The backing store lives in the main repo's `.git`, *outside* the copy, and is
reached through the sandbox grant exactly as before; only the copy's location moves.

**Per-service segment.** The copy dir and the per-run branch each carry a leading
service segment: **`.afkd/worktrees/<service>/<token>`** and **`afkd/run/<service>/<token>`**.
`RunKind::Interval`/`Manual` are not service-qualified, so two services sharing a
`work_dir` and firing the same second mint the *same* run token; without the segment the
second `create` would `-B`-reset the first's branch and remove its live checkout. The
segment moves uniqueness to the `<service>/<token>` pair — mirroring the per-service
scratch root (`.afkd/runs/<service>`, §6b analogue) and the already-qualified lifecycle
token. Un-namespaced construction (unit tests) keeps the plain `afkd/run/<token>` shape.

---

## 4. Decision — `.afkd/skills` is a *search* root, not afkd-owned committed content

afkd keeps `<service root>/.afkd/skills` as a place it **searches** for named skills
(ADR-0017 §5 root 1), but drops the framing that it is "the project's committed skills."
It is simply a project-local directory afkd *reads* if it is present; whether the
project commits anything there is the project's choice, not something afkd owns,
requires, or writes. **How a repository structures its own skills, outside afkd's
usage, is not afkd's concern.** This keeps root 1 useful (a repo can drop in skills
afkd will find) without afkd claiming or mutating committed repo content — consistent
with §2's read/write split. The user root `~/.afkd/skills` and the bundled root are
unchanged.

---

## 5. Decision — staged (linked) skills live under `.afkd/`, never `.claude/`

The consequence of §2 for ADR-0017's link step: the resolved skills afkd stages for a
worker must land **under `.afkd/` scratch, never in the working tree's `.claude/`**.
The *mechanism* — staging the resolved skills as an in-place plugin under the scratch
area and pointing the vendor CLI at it with `--plugin-dir`, rather than symlinking into
`<working_dir>/.claude/skills` — is detailed in the **ADR-0017 revision** (§4/§6 there),
which this ADR's invariant forces. The relevant facts (the vendor offers no
arbitrary-skills-dir discovery; an in-place `--plugin-dir` plugin is the one mechanism
that keeps the link target out of `.claude/`; it follows external symlinks, requires flat
skill dirs, and needs a generated manifest) were established empirically and are recorded
there.

---

## 6. Consequences

- **One ignore line, one rule.** `.afkd/` covers every runtime artifact afkd writes;
  reviewers never see afkd output proposed for commit, and afkd never edits the
  project's tracked tree on its behalf.
- **`.claude/` is the project's.** afkd reads the working tree but does not plant
  ephemeral state in the vendor's config dir — removing the smell and a class of
  "why is this symlink in my repo" surprises.
- **Worktrees are namespaced.** `.afkd/worktrees/<service>/<token>` replaces the sibling
  `.afkd-worktrees`; the per-service segment keeps two services sharing a `work_dir` from
  colliding (§3), and the backing-store grant (ADR-0015 §6) is untouched.
- **Reusable invariant.** Future runtime artifacts (caches, logs, staged inputs) inherit
  §2 by default instead of each re-deciding a location.
- **Cost.** A one-line constant change in the worktree adapter (plus a doc comment in a
  test), the ADR-0017 revision and its eventual implementation, and a doc reframe of the
  skill search-root wording. No port, DSL, or sandbox-algebra change.
