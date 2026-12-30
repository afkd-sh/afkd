# ADR-0017 — Skill resolution and linking

Status: accepted; **implemented**. Additive — it wires an already-parsed
config key and an already-defined seam; no existing config breaks and no agent that
names no skill changes behaviour. **The search-root list is amended by
[ADR-0062](0062-two-tier-bundled-skills.md)** — bundled skills reach a run as a
**virtual lowest-precedence root** sourced straight from the binary's embed (its §12
amendment; the persistent `~/.afkd/skills_system` reconcile root of its original §3 was
retired before implementation). **A fourth tier is added by
[ADR-0082](0082-plugins.md)** — an installed plugin supplies skills from its own
`skills/` directory, reached by a name that opens with the plugin's own name
(`inbox/triage`), searched after both physical roots and before the embed. Precedence is
project → user `~/.afkd/skills` → installed plugin → embed, first-hit-wins unchanged, so
an override still wins and a plugin can never shadow a bundled name. **The name-flatten separator is superseded by
[ADR-0021](0021-skill-flatten-kebab-case.md)** — the staged segment now joins with
kebab-case `-` (e.g. `code-review`), not `__`; the `__` examples below (§59, §230, §362)
and the §292/§362 spelling contradiction are retained as the historical record and
resolved there. **An unresolved name is logged, and a jailed send's skills are staged by the
daemon** (the amendment at the head of §5). Everything else (resolution, linking,
grants, the bundled skill) stands.

**Builds on [ADR-0005](0005-agentic-runtime.md)** (the `FileSystem` seam, the
interpreter's `run_agent` chokepoint, the `WorkerTask` value), **[ADR-0006](0006-provider-architecture.md)**
(the vendor-blind core; settings opaque to the core; the precedent that a genuinely
generic agent fact — `timeout` — is pulled *out* of the opaque settings), reuses the
**[ADR-0007](0007-config-dsl-revision.md)** space-list grammar and replace-on-override
merge, respects **[ADR-0011](0011-sandbox-composition.md)**/**[ADR-0015](0015-sandbox-scoping-and-worktree-union.md)**
(granted dirs bound by the confiner; read-only carve-outs inside a read-write grant),
and follows the **[ADR-0014](0014-doctor-host-readiness.md)** standalone-declaration
pattern (a vendor-specific fact declared by the provider and read by the wiring at
construction, never through a run-time seam).

Scope: implement the resolve → link → grant step. It changes **no** trait — not `Worker`, not
`Trigger`, not `FileSystem` — and names no OS API in `engine`/`config`.

---

## Revision — 2026-06-24: skills stage under `.afkd/` scratch, never `.claude/`

This ADR is design-not-shipped, so the changes below are a **migration of the design**,
not a breakage. They are driven by **[ADR-0019](0019-afkd-runtime-namespace.md)** (afkd
writes its runtime artifacts only under `.afkd/`, and never into the target repo's tree
or a `.claude/` directory) and by empirical findings about the vendor CLI (recorded under
"Empirical basis" below). Where this revision conflicts with §4/§5/§6/§7/§10 as originally
written, **this revision wins**; the original text is kept for the reasoning it still
carries.

> **Superseded — 2026-07-12 (see [ADR-0062 §11](0062-two-tier-bundled-skills.md)).** §6's
> outside-tree read-only skill grant and the "Empirical basis" stance that *afkd keeps its
> symlink seam (no copy)* are both superseded: staging now **copies** the resolved dir
> (mode bits preserved) into the run's scratch and contributes **no** reachable/read-only
> grant — the copy already lives inside read-write scratch. Skills are writable-but-throwaway
> per run. The §6 text below is retained for its reasoning about the original symlink design.

**What changes:**

1. **The link target leaves `.claude/`.** The original §6 symlinked each resolved skill
   into `<working_dir>/<discovery-subdir>/<name>` with the discovery subdir declared as
   `.claude/skills` (§4). That writes ephemeral afkd artifacts into the project's own
   `.claude/` tree — the smell ADR-0019 §2 forbids. Replaced by: afkd **stages the
   resolved skills as an in-place plugin under `.afkd/` scratch** and the **claude
   provider points the CLI at it with `--plugin-dir <scratch-plugin>`**. Nothing is ever
   written into `.claude/`.

2. **The vendor token changes from a discovery *subdir* to a launch *flag* + a staging
   layout.** The provider no longer declares `.claude/skills`; it (a) owns the
   `--plugin-dir` argument (vendor knowledge, added at the spawn the same way other
   vendor args are) and (b) emits the plugin's `.claude-plugin/plugin.json` manifest. The
   engine still owns resolution (the vendor-blind search-root walk) and still **links via
   `link_skill`**, now into the staged plugin's flat `skills/` directory under scratch
   rather than under `working_dir`. The engine hands the provider the staged plugin path;
   it names no `.claude`, no `plugin.json`, and no `--plugin-dir` literal.

3. **Skill names are staged flat; namespacing is the plugin's, not a nested path.** A
   `--plugin-dir` plugin discovers skills only as **direct** children of `skills/`
   (`skills/<name>/SKILL.md`); a nested `skills/a/b/SKILL.md` is silently ignored. So a
   namespaced config name like `code/review` is **flattened** to one staged segment
   (e.g. `code__review`), and the worker addresses it as `<plugin>:code__review`. This
   **resolves the §10 "namespaced-name leaf semantics" open question**: not a nested
   `.claude/skills/code/review/`, but a flat plugin skill. The flatten transform is an
   implementation detail; the config-facing `skills code/review` spelling is unchanged
   and the skill still auto-surfaces to the model by its `description`, so the addressing
   form is cosmetic for a headless worker.

4. **`.afkd/skills` (search root 1) stays, reframed.** It remains a place afkd
   *searches* (ADR-0019 §4); it is **not** "the project's committed skills" and afkd
   neither requires nor writes committed content there. The §5 table wording is corrected
   below.

5. **Bundled script env var.** §7's bundled skill referenced `$CLAUDE_SKILL_DIR`. Under a
   `--plugin-dir` plugin the analogous value is `${CLAUDE_PLUGIN_ROOT}`, and testing
   showed it is **substituted by the CLI when it reads `SKILL.md` but is *not* exported
   into Bash-tool subprocesses**. A bundled helper must therefore receive its plugin-root
   path from the `SKILL.md` command line (where substitution happens), not read it from
   the environment at runtime. The bundled-skill design in §7 is updated accordingly when
   it is built.

**What does NOT change:** `skills` is still a typed core `Agent` fact (§3); resolution is
still a pure, vendor-blind, first-root-wins search-root walk through the `FileSystem` seam
(§5); linking is still `link_skill` (never-overwrite); resolved dirs are still granted
**read-only-reachable** under the sandbox (§6), and now the staged plugin dir under
scratch is granted reachable too (it holds the symlinks whose targets are the resolved
dirs). The three search roots (§5) are unchanged in spelling.

**Empirical basis** (Claude Code 2.1.168; `claude --plugin-dir <abs> plugin details <name>`
plus live `-p` invocations): the CLI exposes **no** settings key, env var, or flag to
discover skills from an arbitrary directory — the only mechanism that keeps the target out
of `.claude/` is `--plugin-dir`. An **in-place** `--plugin-dir` directory (not a `.zip` or
marketplace install) **follows external symlinks** for both discovery and invocation, so
afkd keeps its symlink seam (no copy). Skills must be **flat**; a `plugin.json` manifest
is required in practice (a manifest-less dir loads with zero skills); plugin skills are
addressed `<plugin>:<skill>`. **Caveat to preserve:** the symlink-following holds for
in-place dirs only — do **not** later switch to `.zip`/marketplace packaging without
revisiting, as those drop symlinks that escape the plugin dir.

---

## 1. Context

A worker block already accepts a `skills` space-list (`skills code/review git/commit`,
ADR-0007), the grammar parses it, and the `claude` provider reads it into a typed field
(`crates/claude/src/settings.rs`). The `FileSystem` seam already declares
`link_skill(src, dst)` and `afkd-system` implements it as a never-overwrite symlink
(`crates/system/src/fs.rs`). The granted-dirs plumbing already carries extra reachable
directories onto the `WorkerTask` and binds them at the spawn chokepoint.

**Nothing calls any of it.** The names are parsed and inert; `link_skill` has no caller;
an agent today receives only the scratch dir as a granted directory. The marker comment
at `crates/engine/src/interp.rs` says as much: *"resolved skill dirs would be appended
here once skill preparation lands."*

The reason it stalled is a real separation-of-concerns tension:

- **The skill names live in the opaque vendor settings.** The core treats a worker
  block's body as an opaque `SettingsTree` it must never inspect (ADR-0006 §5), so the
  engine cannot read `skills` out of it.
- **The grant must be assembled by the engine.** Every other granted dir (scratch, the
  worktree backing store) is assembled at the `run_agent` chokepoint and merely
  *forwarded* structurally by the provider; the confiner binds `granted_dirs`. A skill
  dir that lives outside the working tree is unreachable under a sandbox unless it is in
  `granted_dirs` — which only the engine builds. The provider cannot inject it after the
  fact.
- **The link destination is vendor-specific.** The `claude` CLI discovers skills from
  `<working_dir>/.claude/skills/<name>/SKILL.md`; that path is vendor knowledge the
  engine must not hard-code.

So the engine must learn the skill *names* (today trapped in opaque settings) and the
*discovery subdir* (today not represented at all), while the resolve/link/grant
mechanism itself is generic and already engine-owned. This ADR resolves that.

---

## 2. Decision — a skill is a directory, linked as a unit

A skill is a **directory** whose only required member is a `SKILL.md` manifest (the
native worker format: YAML frontmatter + markdown body; only `description` is needed).
A skill may bundle **scripts, reference docs, and templates** beside `SKILL.md`; the
manifest references them and they are pulled in on demand (progressive disclosure — the
lean `SKILL.md` is always loaded, the heavy detail is read or executed only when used).
This is the recommended shape for any skill that does real work, not an exception:
inline a one-liner, factor anything procedural into a bundled script.

The link unit is therefore the **whole directory**, not a file — which is exactly what
`link_skill` already does (it symlinks the skill dir, so bundled scripts ride along with
no extra work).

This matches the one bundled skill the program already owes: the card-board skill runs a
small helper that posts a comment back to the current card. A helper script, not inline API
calls. See §7 for its worked layout.

---

## 3. Decision — the skill name list is a core, vendor-blind agent fact

`skills` is **promoted out of the opaque `SettingsTree` into a typed field on the core
`Agent`**, exactly as `timeout` already is (ADR-0006 §5): a genuinely generic fact the
engine acts on, pulled out so the engine can see it without inspecting vendor keys.

A skill name is a vendor-blind identifier; the resolve → link → grant mechanism is
identical for every vendor and is already built from engine-owned parts (`link_skill` is
an `engine::FileSystem` method; `granted_dirs` is assembled in the interpreter; the
resolution search is a pure directory walk). The sandbox-reachability requirement (§1)
*forces* the resolved dirs into `granted_dirs`, which only the engine assembles — so the
engine, not the provider, must own the step.

Consequences for the config layer:

- `crates/config` extracts `skills` into `Agent.skills` (like `timeout`), leaving the
  `SettingsTree` without it; the `claude` provider's settings reader drops `skills` and
  its whitelist entry.
- Call-site override merge keeps ADR-0007 semantics — **lists replace, they do not
  append** — now applied to the typed `skills` field in `effective_variant` rather than
  via the generic settings merge. `run_agent reviewer { skills git/commit }` over a
  definition of `skills code/review git/commit` yields `[git/commit]`.
- Skill **order is not semantic**. Resolve → link → grant (§5/§6) acts on the list as a
  set, and shadowing is decided by search-root precedence (§5), not by list position — so
  `skills a b` and `skills b a` name the same agent. The list is therefore sorted before
  the reload's semantic-identity comparison (`afkd_config::StripSpans`) *and* before
  `variant_name` hashes it. **Both, or neither**: sorting in only one would let the reload
  say "nothing changed" while the variant registry mints a different agent. What is *not*
  canonicalized: duplicates (`skills a a` is a different list from `skills a`), an empty
  override (`skills` clears the definition's list; naming no `skills` inherits it), and the
  authored order itself, which survives into the loaded `Agent` and is what the interpreter
  resolves and stages in.

**Alternative considered — leave `skills` in vendor settings and let the provider do all
of skill prep** (resolve + link + add to its own `SpawnSpec.granted_dirs`). Rejected:
granted-dir assembly is a chokepoint responsibility everywhere else (the provider only
*forwards* structural dirs), `link_skill` was placed in the engine seam on purpose, and
the resolution walk is pure logic that belongs where it is unit-testable against a fake
`FileSystem`. Pushing it into every vendor duplicates that and inverts the established
grant ownership.

---

## 4. Decision — the discovery subdir is the one vendor-specific input, declared by the provider

> **Superseded by the Revision above.** The vendor-specific input is now a `--plugin-dir`
> launch flag + a generated plugin manifest, not a `.claude/skills` discovery subdir. The
> *shape* of this decision holds — exactly one vendor token, declared by the provider, the
> engine stays vendor-blind — only the token changes. The rest of this section describes
> the original discovery-subdir form.

The single non-generic fact — *where does this worker discover skills?* — is declared by
the provider and read by the wiring at construction, following the ADR-0014
`DeclaresHostNeeds` pattern (a standalone declaration consumed as data, never a run-time
seam, never a downcast):

- The `claude` provider declares its discovery subdir as `.claude/skills`.
- A worker kind that has no skills concept declares **nothing**; skill linking is then a
  no-op for its agents (silence by omission, as with host needs).

The wiring assembles a small `kind → discovery-subdir` map and the search roots (§5) into
a **skill-preparation config** injected into the interpreter — the same way the
interpreter already receives its `FileSystem`, workflows, and agents. The engine consumes
the subdir as an **opaque relative path**; it names no `.claude` literal itself.

---

## 5. Decision — resolution: three search roots, first hit wins, unresolved dropped

> **Amended 2026-12-05 — an unresolved name is logged; a jailed send's skills are staged by the daemon.**
> A name that resolves nowhere, or that is not a plain relative path (a `..`, a root, or an
> empty or `.` segment), is still skipped and never fatal, but with one run-log line naming
> the skill and the places afkd looked; that replaces the "silently dropped" sentence below.
> A send inside a jail does not resolve in the jail, whose file system need not see the
> config directory: it asks the daemon over the jail channel, so the resolution and the copy
> into the run's scratch happen in the daemon, and the jail takes back the staged plugin dir.

> **Amended 2026-08-19 by [ADR-0075](0075-xdg-base-directories.md) — root 2 is
> `~/.config/afkd/skills`, and the "no XDG vocabulary" instruction below is withdrawn.**
> The user tier moved with the rest of afkd's config family into
> `$XDG_CONFIG_HOME/afkd` (default `~/.config/afkd`); with `$AFKD_HOME` set it is that
> directory's own `skills/`, flat. The closing parenthetical of this section — "No XDG
> base-dir vocabulary — a plain `~/.afkd`" — records a rule ADR-0075 **reversed** and is
> no longer binding. Root 1 (`<service root>/.afkd/skills`, ADR-0019's project namespace)
> is unchanged: it hangs off the project tree, not off afkd's home.

Each name in `Agent.skills` is resolved to a directory by searching these roots **in order**;
the first root that holds a directory of that name (containing a `SKILL.md`) wins. A name
that resolves nowhere is **silently dropped**, never fatal.

| Order | Root | Meaning |
|---|---|---|
| 1 | `<service root>/.afkd/skills/` | a project-local directory afkd *searches* (not afkd-owned committed content — see the Revision above and ADR-0019 §4) |
| 2 | `~/.afkd/skills/` | the user's personal, machine-local skills |
| 3 | *bundled* — resolved relative to the afkd executable | skills shipped with the program |

A skill **name is a relative path**, so it may be single-segment (`review`) or namespaced
(`code/review`, `trello/commenting`); the name is joined under each search root to resolve
and under the discovery subdir to link. So `code/review` resolves at
`<root>/.afkd/skills/code/review/SKILL.md` (root 1). (Per the Revision above, the
*link* target is no longer `<working_dir>/.claude/skills/code/review/`: the resolved skill
is staged flat — `code__review` — into a plugin under `.afkd/` scratch and reached via
`--plugin-dir`, never written into `.claude/`.)

The exact spellings of the three roots are call-site constants (like `SCRATCH_SUGAR`) so the
resolution logic is independent of the spelling. (No XDG base-dir vocabulary — a plain
`~/.afkd`.)

---

## 6. Decision — link into the discovery dir; grant the target read-only; failures are non-fatal

> **Superseded by the Revision above** on *where* the link lands: into the flat `skills/`
> of a plugin staged under `.afkd/` scratch, not `<working_dir>/.claude/skills`. The
> grant, never-overwrite, and non-fatal-failure rules below are unchanged, and the staged
> plugin dir is additionally granted reachable. The original working-dir/`.claude` form is
> described below.

For each resolved skill dir, the engine, at the `run_agent` chokepoint:

1. **Links it as a unit** via `link_skill` into `<working_dir>/<discovery-subdir>/<name>`
   (e.g. `.claude/skills/code/review`), creating missing parents. `link_skill` **never
   overwrites an existing leaf**, so a skill the project already placed in its own working
   tree wins over any resolved one — the highest-precedence "project's own" copy, realised
   by the no-overwrite rule rather than a fourth search root.
2. **Grants the resolved dir reachable** by appending it to the task's `granted_dirs`
   **as a read-only carve-out** (ADR-0015 §6). The symlink target lives outside the
   working tree, so a confined agent could not otherwise traverse it; read-only means a
   confined agent cannot mutate a shared or bundled skill (one run cannot poison a skill
   for the next). A bundled helper script granted read-only is still **executable** —
   read-only forbids writing it, not running it — so script-backed skills work confined.
3. **Logs and skips a link that cannot be made** — never fatal.

The skill grants join the existing granted set (scratch dir, and inside a worktree body
the backing store) and flow through the unchanged `WorkerTask` to the spawn chokepoint.
Inside a worktree body `working_dir` is the isolated copy, so skills link into the copy's
`.claude/skills/` — correct, since that is where the confined run reads them.

**Alternative considered — skip per-skill symlinks and grant the skill *roots* via
`--add-dir`** (the `claude` CLI auto-loads `.claude/skills/` from any `--add-dir` directory).
Rejected as the default: it is all-or-nothing — every skill present in a granted root would
activate, not just the ones the agent named — defeating the point of an explicit `skills`
list. The selective symlink-into-working-dir is what the design calls for. (The auto-load
remains available as a future opt-in for a "grant a whole skill library" mode if a need
appears.)

---

## 7. Decision — the bundled skill set ships with the program; `trello/commenting` is script-backed

The program ships a bundled skills tree (search root 3) containing at least the card-board
skill the trello integration owes. It is a directory with a manifest and a helper script,
linked as a unit (§2):

```
trello/commenting/
├── SKILL.md          # when to comment; calls the helper
└── comment.sh        # posts via the card-board web service
```

```yaml
---
name: trello-commenting
description: Post a progress or result comment back to the Trello card this run works on.
allowed-tools: Bash(*/comment.sh *)
---

## Post a comment to the active card

Run the bundled helper with your message:

!`"$CLAUDE_SKILL_DIR/comment.sh" "your comment text"`

It reads the card id from `$TRELLO_CARD_ID` (or `$AFKD_SCRATCH_DIR/card/id`) and the
board credentials from `$TRELLO_API_KEY` / `$TRELLO_TOKEN`.
```

`comment.sh` owns the API mechanics and the marker conventions
(`crates/trello/src/trigger.rs`), keeping the always-loaded `SKILL.md` lean and the posting
logic single-sourced. The env it reads is exactly what the trello trigger already merges into
the worker child (`ENV_*` in `trigger.rs`); this ADR adds no new env. On a post failure the
helper exits non-zero and the manifest tells the agent to surface it rather than retry.

Using it from config needs only the name on the worker:

```
agent worker {
  worker claude { skills trello/commenting }   # bundled; resolves at search root 3
}
```

---

## 8. Crate placement

| Concern | Home |
|---|---|
| Extract `skills` from the worker block into the typed `Agent.skills`; drop it from the opaque settings + the claude whitelist; apply replace-on-override in `effective_variant` | `afkd-config` (+ `afkd-claude` settings reader) |
| The skill-preparation step: pure resolution (search-root walk via `FileSystem::exists`), linking via `link_skill`, appending read-only-carve-out grants — called at the `run_agent` chokepoint; unit-tested against a fake `FileSystem` | `afkd-engine` |
| Own the vendor staging contract on the claude provider — per the Revision, the `--plugin-dir` launch flag + the generated `plugin.json` manifest (was: declare the `.claude/skills` discovery subdir) | `afkd-claude` |
| Assemble the search roots + `kind → discovery-subdir` map and inject the skill-prep config into the interpreter | `afkd-app` |
| `link_skill` impl (symlink, never overwrite) — **already done** | `afkd-system` |
| The bundled skills tree (incl. `trello/commenting/` + `comment.sh`) shipped with the binary | repository assets; located at run time relative to the executable |

No new trait and no new vendor name; the discovery subdir is the only vendor token, and it
lives in the vendor crate.

---

## 9. Deferred

- **Grant-a-whole-library mode** — the `--add-dir` auto-load alternative (§6) as an opt-in
  for activating an entire skill root at once. Additive; add only if a real need appears.
- **Skill versioning / pinning** — names resolve by directory, first-root-wins; no version
  constraint. A real need would be a separate, additive feature.
- **A `doctor` skill probe** — `doctor` (ADR-0014) deliberately runs no skill resolution;
  whether a future host-readiness check should warn on a named skill that resolves nowhere
  is out of scope here (today such a name is skipped at run time with a run-log line, per
  the 2026-12-05 amendment to §5).
- **Per-skill credential scoping** — skills inherit the run's merged env wholesale; a
  finer per-skill env grant is not in scope.

---

## 10. Open questions

- **The three search-root spellings (§5).** `<root>/.afkd/skills/`, `~/.afkd/skills/`, and
  the bundled location (relative to the executable, or a build-time install path) are still
  to confirm. Pin them before implementing; they are isolated behind constants so the
  spelling does not touch the resolution logic.
- **Namespaced-name leaf semantics.** *Resolved by the Revision above:* a `--plugin-dir`
  plugin cannot nest skills, so a namespaced name like `trello/commenting` is staged
  **flat** (e.g. `trello__commenting`) and addressed `<plugin>:trello__commenting`, rather
  than as a nested `.claude/skills/trello/commenting/`. The config-facing `skills` spelling
  is unchanged; the flatten transform is an implementation detail to pin when built.
- **Bundled-asset packaging.** How the bundled skills tree is shipped and located at run
  time (alongside the binary, an install prefix, or embedded) — a packaging decision that
  does not change the resolution contract but must be settled before the bundled root is
  real.

---

## 11. Consequences

- **The parsed-but-inert `skills` key becomes usable**.
- **A skill is a directory (SKILL.md + optional scripts/resources), linked as a unit** —
  bundled scripts ride the existing dir symlink with no seam change.
- **One vendor token, one new core fact.** The discovery subdir is the only vendor-specific
  input (declared by the provider, ADR-0014 pattern); `skills` joins `timeout` as a typed
  core fact (ADR-0006 precedent). The engine stays vendor-blind: it links via the seam,
  grants via `granted_dirs`, and names no `.claude` literal.
- **Skills are reachable and tamper-safe under a sandbox.** Resolved dirs are granted
  read-only carve-outs, so a confined agent reads and runs them but cannot mutate a shared
  or bundled skill.
- **A project's own copy always wins**, realised by `link_skill`'s never-overwrite rule
  rather than special-casing — consistent with the search-root precedence.
- **The trello integration's owed send-back path becomes real** via the bundled
  `trello/commenting` skill, connecting the card-board trigger to the one place the program
  sends a message back.
- **Cost** — extract one config key into a typed field + its override merge; one pure
  skill-prep step in the engine with fake-`FileSystem` tests; one declaration on the claude
  provider; the wiring's root/subdir assembly; and authoring the bundled skill tree. No
  trait changes; `link_skill` is already built.
