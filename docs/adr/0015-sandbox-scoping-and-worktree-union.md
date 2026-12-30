# ADR-0015 — Sandbox scoping steps and the worktree read-write union

Status: accepted; **implemented**. The changes below shipped as migrations, not
breakages.

**Supersedes [ADR-0008](0008-agent-isolation.md) §8** (application points / override
semantics) and **builds on [ADR-0011](0011-sandbox-composition.md)** (composition by
per-axis meet, fail-closed invariant, the `afkd-sandbox` policy algebra, the
`Confiner` port). Where this ADR conflicts with ADR-0008 §8 or §4's path handling,
this ADR wins.

Scope: how a sandbox is *applied* in the DSL, how relative paths are treated, and
how a git worktree's backing store is granted to a confined spawn. It changes no
backend and no `Confiner`/`LaunchPlan`/`ResolvedPolicy` type — only the DSL surface,
the relative-path rule, and what the worktree step contributes to `SpawnDirs`.

---

## 1. Context

ADR-0008 introduced the `sandbox` construct and (in §8) attached it as a **per-step
property** at three points — service, agent, and call-site (`run_cmd`/`run_agent`
options blocks) — having explicitly *dropped* an earlier wrapping-scope form.
ADR-0011 then replaced override with composition (the meet down the chain).

Two problems surfaced when working the design through against git worktrees:

1. **Per-step attachment mixes properties and steps.** A control-flow body
   (`in_parallel`, and the worktree step) is a uniform list of steps; bolting a
   `sandbox` property onto `run_cmd` forces a value-only leaf to grow a block, and a
   `sandbox` line inside a worktree body mixes a property with steps. Both fight the
   language's grain.

2. **A confined worktree spawn cannot reach its git backing store.** A worktree's
   `.git` lives in the main repo (the commondir), outside the worktree dir; under
   deny-by-default it is invisible. Its paths carry the per-run token
   (`.git/worktrees/<token>/`, branch `afkd/run/<service>/<token>`), so they cannot be
   named in a static policy — and once relative paths are banned (§4) `read_write "."`
   cannot reach it either.

---

## 2. Decision — one way to apply a policy: the `in_sandbox` scoping step

`sandbox NAME { … }` remains the **only place a policy is defined** (a top-level
definition with a property body; ADR-0008 §3 unchanged).

A policy is **applied** by exactly one construct — a scoping step:

```
in_sandbox NAME {
  <steps>
}
```

- It is an **execution-context wrapper**, joining `in_parallel` (ADR-0009) and the
  renamed `in_worktree` (§3): the `in_` prefix marks "the body runs in this context."
  `if`/`repeat`/`break` stay bare (they direct flow, they do not establish a context).
- Its body is a **uniform list of steps** — no property mixing.
- It takes a **named reference only**. Inline policies are not allowed at the step
  (the body slot is steps; there is nowhere clean for a policy block). Define the
  policy top-level and reference it.
- **Composition is lexical nesting → meet** (ADR-0011): the effective policy at a
  spawn is the meet of every enclosing `in_sandbox` scope. The ADR-0011 "chain" is
  realized by nesting depth; there is no separate call-site/agent/service slot.

This **reverses ADR-0008 §8**: the wrapping scope is restored (as `in_sandbox`) and
per-step attachment is removed.

---

## 3. Decision — remove all per-level sandbox properties; rename `worktree`

- **No `sandbox` property** on `service`, `agent`, `run_agent`, or `run_cmd`. Confine
  a region by wrapping it in `in_sandbox`; confine a single step by wrapping that one
  step. This drops the one wired attachment (`service { sandbox }`) — acceptable, as
  nothing has shipped.

> **Amendment (service level only).** The **service** `sandbox NAME` property is
> **re-added** as *strict sugar* over an **outermost** `in_sandbox NAME` wrapped
> around each lifecycle body (`init`/`run`/`cleanup`). It introduces **no new
> confinement semantics**: the app layer desugars it to a genuine `in_sandbox` at
> construction, so at runtime there is still only the `in_sandbox` mechanism (§2), it
> **composes via the meet** with any inner `in_sandbox` (nesting only narrows, §8),
> and it never overrides or acts at a distance. This sidesteps §1's two rejected
> rationales (property/step mixing; action-at-a-distance override) — the property is a
> spelling of `in_sandbox`, not a competing attachment point. `agent` / `run_agent` /
> `run_cmd` stay property-free (only `in_sandbox` confines them). An unknown NAME is
> the same load-time fault as an `in_sandbox` reference; a looser policy nested inside
> a stricter enclosing scope (including under this property) is a load-time **warning**
> (see §8). The property + warning are proven by the config/app unit tests and the
> `validate`-surface e2e; the code + tests are the source of truth for the exact
> semantics.
- **`worktree` → `in_worktree`**, and the optional `from` keyword is dropped:
  `in_worktree <rev> { steps }`. The parser already treated `from` as optional, so
  this removes it from the grammar, the pretty-printer, and `examples/`.

Net keyword families:

- Execution-context wrappers (`in_` prefix, body = steps): `in_worktree <rev>`,
  `in_sandbox NAME`, `in_parallel`.
- Classic control flow (bare): `if`, `repeat`, `break`, plus the leaf steps.

---

## 4. Decision — relative paths in a policy are a load-time error

`read_only`/`read_write` paths **must be absolute**; a relative path is a
`ConfigError` with a source line. Rationale: a relative path has no well-defined
anchor — today `"."` reaches the backend literally and bwrap resolves it against its
own cwd (the worktree dir), colliding with the structural bind of that same dir, and
resolving to *different* directories for different spawns under one policy. A security
boundary must be unambiguous, and the offline `validate` (ADR-0010) is hermetic and
cannot canonicalize a relative path. Banning them outright (rather than defining an
anchor) is chosen to eliminate the mistake class entirely.

---

## 5. Decision — a worktree is a structural read-write *union*; no VCS axis

The worktree's backing store is **not** expressed in the DSL and there is **no
`git`/`history`/VCS axis**. Instead the worktree step contributes the backing store
to `SpawnDirs` alongside the working tree, and both are **forced read-write** by
composition — the same structural-forcing mechanism that already forces `working_dir`
(ADR-0011 §4.3), now over the union.

> **Amendment (2026-12-17).** `working_dir` is no longer structural (ADR-0011 §4.3,
> 2026-12-17 amendment): `compose` binds it only as the grant reaches it. The worktree's copy
> stays read-write because `with git.worktree` puts the copy's path first in the `read_write`
> of the backing store it stamps on its body, so the copy is forced through the granted dirs,
> beside the backing store, not as the working dir.

Why no axis: a worktree is torn down after its body runs, so work not written to the
backing store is discarded. A worktree that can edit files but cannot write its
backing store cannot **persist** anything — it is pointless, not "read-only." There
is therefore only one functional setting (read-write), and an axis with one valid
value is not an axis. Read-only / "no-git" worktrees only become meaningful with a
diff-harvest step (§7), which is deferred.

Consequence: the sandbox vocabulary stays exactly `network` / `read_only` /
`read_write`. **All VCS knowledge lives in the worktree backend**
(`afkd-system`'s worktree adapter) that populates `SpawnDirs` — the same SoC seam
by which `afkd-bwrap` owns bwrap specifics and `engine`/`config` name no tool.

---

## 6. Decision — v1 backing-store scope: close escape vectors only

The forced-read-write union is **scoped by the backend** to close sandbox-escape
vectors, while keeping everything git needs for normal `add`/`commit` writable:

- **Read-only**: `.git/hooks` and `.git/config` (and any `config.worktree`). A
  confined agent must not be able to plant a hook or set `core.hooksPath` /
  `filter.*` / `core.fsmonitor`, because afkd runs git **unconfined** around the
  repo (e.g. `git worktree remove` at teardown, and every future run), so a planted
  hook or config-injected command would execute **outside** the sandbox. Normal
  commit flows never write these, so read-only does not break the workload.
- **Read-write**: everything else git writes — `.git/objects`, `.git/refs`,
  `.git/logs`, `.git/packed-refs`, `.git/HEAD`, and the per-worktree gitdir
  (`.git/worktrees/<token>/`).

This is a **backend-internal** decision: it is invisible in the DSL and lives in the
worktree adapter + the structural-forcing path, not in any policy vocabulary.

> **Note ([ADR-0019](0019-afkd-runtime-namespace.md) §3):** the worktree *copy* itself
> lives at `.afkd/worktrees/<service>/<token>` (inside afkd's runtime namespace, with a
> per-service segment so two services sharing a `work_dir` never collide), not the
> sibling `.afkd-worktrees`. That is the copy's location only; the backing-store grant
> above — which reaches the main repo's `.git`, *outside* the copy — is unchanged.

---

## 7. Deferred

- **Diff-harvest step** — harvest a worktree's diff from the unconfined parent before
  teardown. Would make read-only / no-backing-store worktrees meaningful (work
  survives without the agent committing); reintroduce them as a deliberate, additive
  opt-in only if/when harvest exists.
- **Identity-bound agent default sandbox** — a policy bound to an `agent` definition
  (a floor wherever it runs), composed with enclosing scopes. Dropped from v1 to keep
  one mechanism; additive later without breaking configs.

---

## 8. Consequences

- **One mechanism for confinement** — `sandbox` defines, `in_sandbox` applies.
  Effective policy is read by walking enclosing scopes lexically — no
  action-at-a-distance. (Per the §3 amendment, the service `sandbox NAME` property is
  a *spelling* of an outermost `in_sandbox` around each lifecycle body — it desugars
  to the one mechanism and so does not reintroduce a competing attachment point; every
  other level stays property-free.)
- **Nesting only narrows; widening is a warning** — because composition is a meet, an
  inner scope that declares access its enclosing (composed) scope does not grant is a
  no-op or an accidental lockout. `validate` emits a non-fatal warning naming both
  scopes and the widening axis (network mode or fs path); the run still proceeds.
- **No property/step mixing** — every control-flow body stays a uniform step list.
- **The DSL gains zero VCS vocabulary** — worktree git access is structural and
  tool-blind; `config`/`engine`/the sandbox algebra name no VCS, same as they name no
  bwrap.
- **Security boundaries are unambiguous** — absolute paths only; the backing-store
  union closes the hook/config escape by construction; fail-closed (ADR-0011 §5)
  unchanged.
- **Cost** — grammar/printer changes (`in_worktree`, `in_sandbox`, drop `from`,
  remove the four properties), a relative-path check in `afkd-config`, and a
  `SpawnDirs` extension + scoped forcing in `afkd-system`/`afkd-sandbox`. No
  backend or port change.