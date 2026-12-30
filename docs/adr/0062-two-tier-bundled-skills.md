# ADR-0062 — Two-tier bundled skills: a reconciled `skills_system` root and user `skills` overrides

Status: accepted; **superseded (2026-11-09)**: afkd bundles no skills; a skill resolves
through the project, config-directory and installed-plugin tiers (configuration.md, Skills;
lang-design 22.83). Before that, **implemented** (the §12 + §13 amendments below were the
shipped form — §4's numbered bootstrap steps are the superseded original record).
Additive to the runtime contract — it
adds one search root and splits the first-run bootstrap into two tiers; no config breaks
and an agent that names an existing skill resolves it to the same content (or a fresher
one). **Amends [ADR-0017](0017-skill-resolution-and-linking.md)** (the search-root list
grows a third, afkd-owned root) and **[ADR-0020](0020-afkd-home-and-bootstrap.md)** (the
run bootstrap gains a reconcile tier); **closes ADR-0020 §9's first open question** (the
deferred "refresh stale bundled skills" path) by making the refresh automatic rather than
an opt-in `afkd sync`.

**Builds on [ADR-0017](0017-skill-resolution-and-linking.md)** (skill = a directory,
resolved first-hit-wins across ordered search roots through the `FileSystem` seam, staged
flat and granted read-only), **[ADR-0019](0019-afkd-runtime-namespace.md)** (afkd writes
its artifacts only under `.afkd/`, never `.claude/`), and **[ADR-0020](0020-afkd-home-and-bootstrap.md)**
(the `~/.afkd/` user home; `run`-only bootstrap; bundled skills + config template embedded
in the binary via `include_dir!`/`include_str!`; fill-missing/never-overwrite seeding).

---

## 1. Context — bundled skills go stale and there is no safe refresh

ADR-0020 §3 seeds bundled skills into the **same directory** as the user's own skills
(`~/.afkd/skills`, ADR-0017 search root 2) with a **whole-skill, never-overwrite** rule.
Once `~/.afkd/skills/<name>/` exists, a newer binary never propagates its version of that
skill. ADR-0020 §3 accepts this cost explicitly and §9 defers the fix:

> once `~/.afkd/skills/<name>/` exists, a newer binary's version of that skill is not
> propagated. This is accepted. A future explicit refresh path (e.g. an `afkd
> sync`/`--refresh` command) is left as an open question (§9).

The reason the bootstrap **must** be never-overwrite is stated in the same section: *"The
user's config and skills are theirs. A bootstrap that overwrote them would clobber edits
on every start."* That constraint exists **only because bundled and user skills share one
directory.** If afkd's own copies lived in a directory the user is not invited to edit, the
constraint dissolves and afkd could keep that directory reconciled to the binary on every
run — no staleness, no `afkd sync`, no user action, and no clobber of anything the user
owns.

`SkillPrep` already resolves a skill name across an **ordered list of N roots**, first hit
wins (`crates/engine/src/skills.rs`), and the app assembles that list per service
(`skill_prep_for`, `crates/app/src/lib.rs`). Adding a root is a wiring change, not an
engine change.

---

## 2. Decision — two tiers: `skills` (yours) and `skills_system` (afkd's)

Split the single user-home skills location into two sibling directories under
`~/.afkd/`, with distinct ownership and distinct bootstrap treatment:

| Directory | Owner | Bootstrap treatment | Resolution precedence |
|---|---|---|---|
| `~/.afkd/skills` | **the user** | fill-missing only; **never touched** once present (unchanged from ADR-0020 §3) | **higher** (overrides win) |
| `~/.afkd/skills_system` | **afkd** | **reconciled to the embed on every `run`** — write-if-diff + prune (§4) | **lower** (the default) |

The user customizes a bundled skill by **copying its directory up one tier**, from
`skills_system/<name>/` into `skills/<name>/`; the copy shadows the reconciled original by
search-root precedence (§3). afkd never writes into `skills/` except to ensure it exists,
so a user copy is safe forever. afkd fully owns `skills_system/` and may overwrite or
delete anything in it, so bundled skills stay in lock-step with the binary.

This restores ADR-0020 §3's "never clobber user state" guarantee **by construction**: user
state and afkd state no longer share a directory, so the reconcile tier is free to
overwrite without ever touching anything the user authored.

---

## 3. Decision — a third search root; overrides beat system

`skills_system` joins the ADR-0017 resolution list as a **new, lowest-precedence root**.
The per-service ordered roots (`skill_prep_for`) become:

| Order | Root | Meaning |
|---|---|---|
| 1 | `<service root>/.afkd/skills` | project-local dir afkd *searches* (ADR-0019 §4) — unchanged |
| 2 | `<home>/.afkd/skills` | the user's overrides — unchanged spelling, now purely user-owned |
| 3 | `<home>/.afkd/skills_system` | afkd-owned bundled skills, reconciled each run — **new** |

First-hit-wins is unchanged, so precedence reads **project → override → system**: a
project-local skill shadows a user override, which shadows the bundled default. Root 3 is
omitted when no home anchor is set (`home_dir()` is `None`, ADR-0020 §9), exactly as root 2
already is, so resolution stays well-defined.

`skills_system` is a *lower* root than `skills` precisely so an override wins. This is the
first search root afkd itself populates — roots 1 and 2 are only ever *searched* — which is
what lets it also be the one afkd is free to reconcile.

---

## 4. Decision — the bootstrap gains a reconcile tier for `skills_system`

`bootstrap_into` (`crates/app/src/bootstrap.rs`) keeps its two additive steps and gains a
third, reconciling step. In order, still `run`-only and still before config load
(ADR-0020 §3 "why run only" is unchanged — reconcile is a side effect of *starting work*):

1. **Ensure the tree** — `create_dir_all` for `~/.afkd/`, `~/.afkd/skills/`, and now
   `~/.afkd/skills_system/`.
2. **Seed the config if absent** — unchanged (fill-missing, never-overwrite).
3. **Fill-missing the user overrides tier** — `~/.afkd/skills/` is only *ensured to exist*.
   It is **no longer seeded with bundled skills** (that moves to step 4). It starts empty
   and stays whatever the user puts there.
4. **Reconcile `skills_system` to the embed** — make the directory an exact mirror of the
   binary's bundled `skills/` tree:
   - **Write-if-diff.** For each file in the embed, write it to
     `skills_system/<relpath>` iff it is absent or its bytes differ from the embed. An
     unchanged file is left untouched (no needless write, mtimes preserved). Re-apply the
     executable bit to `*.sh`/`*.py` helpers on write (ADR-0020 §4 — `include_dir!`
     captures bytes, not modes).
   - **Prune.** Delete any file or skill directory under `skills_system/` that the current
     embed does not contain, then remove emptied directories. A skill dropped from the
     binary, or a stray file a user dropped in despite the marker, is removed. The one
     exception is the marker file (below), which is always kept/rewritten.
   - **Marker.** Unconditionally (re)write the ownership marker at the root of
     `skills_system/` (§5).

   Granularity is **per file** here, not per skill: the tier is a full mirror, so a change
   to one helper inside an otherwise-unchanged skill is propagated on its own.

**Failure posture (unchanged in spirit).** Reconcile I/O faults map to the existing
`BootstrapError::Io { path, source }` and abort the run before config load, consistent
with ADR-0020 §3 — the home must be correctly seeded before afkd proceeds. The offending
path is carried so the operator sees exactly what could not be written or pruned.

**Why write-if-diff, not nuke-and-repave.** Deleting the tree and rewriting it every run
would be simpler and equally correct (nothing there is the user's), but it churns inodes
and mtimes on every start and forces needless writes. The rule is write-if-
diff: touch only what actually changed.

---

## 5. Decision — an ownership marker warns that `skills_system` is rewritten

The reconcile step writes a single marker file at the root of `skills_system/`:

```
~/.afkd/skills_system/.WARNING-afkd-will-override-all-changes-in-this-directory
```

Its body is a short plain-text notice (no em dashes — it is a user-facing string, per the
repo UI-string convention):

```
This directory is owned and managed by afkd.

It is reconciled to the skills bundled in the afkd binary on every run: any file
you add here will be deleted, and any edit you make will be overwritten.

To customize a bundled skill, copy its whole directory up one level into
~/.afkd/skills/ and edit it there. Your copy takes precedence and is never touched
by afkd.
```

The marker is **content, not a skill** — it carries no `SKILL.md`, so the embed walk
(`bundled_skills`) and the engine's resolution (which probes for `<name>/SKILL.md`) both
ignore it, and it lives at the tier **root**, never inside a skill directory, so it never
rides along into staging. The prune step whitelists it; every run rewrites it, so deleting
it self-heals.

**On the leading dot (deliberate).** The name is a dotfile, so `ls` hides it by default —
it is a tripwire found by anyone who lists with `-a` after losing an edit, not a banner
seen while browsing. This visibility trade-off was raised in design and the dotted name was
chosen anyway: `skills_system` is not a directory users are meant to browse, and the
warning's real job is to explain the loss *after* it happens and point at the override
path, which the dotfile does.

---

## 6. Decision — migrating an already-bootstrapped home

An existing user has bundled skills sitting in `~/.afkd/skills` (from the old ADR-0020 §3
seeding). After this change that directory is the **overrides** tier, so those copies
**shadow** the freshly reconciled ones in `skills_system` — a silently stale copy the user
never asked to pin.

Behavior stays **correct** (the stale copy simply wins, as any override would), so
migration is a UX nicety, not a correctness fix. The reconcile step performs one **safe**
self-heal:

- For each directory in `~/.afkd/skills/<name>/` whose name matches a currently-bundled
  skill **and** whose contents are **byte-identical** to the current embed, delete it. It
  is an unmodified bundled copy; removing it lets the name resolve from `skills_system`
  with provably identical content, so the agent sees no change.
- A copy that **differs** from the embed is left untouched — it may be a user edit, or an
  older bundled version the user would want refreshed; either way afkd must not guess.
  Overrides win, so the user keeps their (possibly stale) copy until they delete it
  themselves. This ambiguity is the residual cost, and it is bounded to *edited* copies.

The safe self-heal is opt-in-cheap and provably non-destructive; it is recommended but may
ship after the core split (§9).

---

## 7. Crate placement

| Concern | Home |
|---|---|
| Add `SKILLS_SYSTEM_SUBDIR_LEAF = "skills_system"` beside `SKILLS_SUBDIR_LEAF` | `afkd-app` (`crate::paths`) |
| Split `bootstrap_into` into fill-missing (config + ensure `skills/`) and reconcile (`skills_system`: write-if-diff, prune, marker) | `afkd-app` (`crate::bootstrap`) |
| Add root 3 (`<home>/.afkd/skills_system`) to the per-service search-root list | `afkd-app` (`skill_prep_for`) |
| The safe migration self-heal (byte-identical override copies) | `afkd-app` (`crate::bootstrap`), optional (§6/§9) |
| Update the embedded config-template comments to name both tiers | `afkd-app` (`assets/default-config.conf`) |

No engine change: `SkillPrep` already takes an ordered root list and resolves first-hit-
wins. No new trait, no new vendor token, no OS API named in `engine`/`config`.

---

## 8. Deferred / out of scope

- **A `skills` CLI helper** (`afkd skills list`, or an `override <name>` that does the
  copy-up-one-tier for the user) — an ergonomic follow-up; the manual copy works today.
- **Per-skill pinning** — a way to freeze one bundled skill against reconcile without
  copying it up. Not needed: copying up *is* the freeze.
- **Reconcile of the config template** — the template stays fill-missing/never-overwrite
  (ADR-0020 §3); only skills gain a reconcile tier. Config is genuinely the user's
  document; a bundled skill is afkd's asset.

## 9. Open questions

- **Whether the §6 migration self-heal ships with the core split or after it.** The split
  is correct without it; the self-heal only removes silently-stale *unmodified* copies. It
  can land in the same change or a follow-up.
- **Marker discoverability.** The dotted name (§5) is a deliberate tripwire, not a banner.
  If field reports show users editing `skills_system` and losing work without ever seeing
  the marker, a non-dotted `WARNING-...` name (visible to a plain `ls`) is the fallback —
  recorded here so the trade-off is revisited with evidence, not re-litigated blind.

## 10. Consequences

- **Bundled skills never go stale.** A binary upgrade propagates every bundled skill on the
  next `run`, with no user action and no `afkd sync` — closing ADR-0020 §9's first open
  question by making the refresh automatic and its removal (a skill dropped from the binary)
  automatic too.
- **User state is clobber-proof by construction.** afkd's assets and the user's edits live
  in different directories; the reconcile tier can overwrite freely because it owns
  everything it touches. ADR-0020 §3's never-overwrite guarantee holds for `skills/` exactly
  as before.
- **Overrides are explicit and legible.** Customizing a bundled skill is "copy it up one
  tier and edit"; the two-tier layout plus the marker make the ownership boundary something
  a user can see, not a rule buried in a comment. Dev/test parity (ADR-0020 §4) is
  preserved — the embed is the single source for `skills_system` in dev and installed alike.
- **One new root, one new bootstrap tier, no engine change.** The cost is a `paths` const, a
  reconcile routine (write-if-diff + prune + marker) beside the existing seeder, one added
  search root in `skill_prep_for`, a config-template comment, and an optional migration
  self-heal — all in `afkd-app`, all unit-testable against a temp home the way
  `bootstrap_into` already is.

## 11. Amendment (2026-07-12): skills stage by copy, not symlink; the grant drops

Per-run skill staging changes from **symlink → copy** for every tier (project, user
`skills`, `skills_system`). Skills aren't edited mid-run, so a frozen per-run copy is
correct and makes the scratch staging dir self-contained. Concretely:

- **Staging copies the resolved dir** into `<scratch>/<staging-subdir>/skills/<flat>`
  instead of symlinking it. The copy is mode-preserving (`std::fs::copy` carries the
  permission bits), so a skill's executable helpers — e.g. the trello skill's `*.py` —
  keep their exec bit. `link_skill` ([crates/system/src/fs.rs](../../crates/system/src/fs.rs))
  keeps its never-overwrite guard and its name; only its body becomes a recursive copy.

- **The outside-tree read-only skill grant is removed.** Because the copy physically
  lives inside the run's scratch — which the agent already reaches (`--add-dir`, and
  under a sandbox iff the policy names it, ADR-0011 §4.3) — the agent runs it with no
  extra reachable/read-only carve-out. `prepare_skills`
  ([crates/engine/src/skills.rs](../../crates/engine/src/skills.rs)) therefore returns just
  the staged plugin dir (`Option<PathBuf>`) rather than the old `SkillGrants`. This is a
  deliberate departure from **ADR-0017 §6**'s read-only carve-out and its Revision's
  "keeps its symlink seam (no copy)" stance (both superseded — see the note atop
  ADR-0017's Revision). Skills are now **writable-but-throwaway per run**: a mutation dies
  with the run and cannot poison the source, which is no longer reachable at all.

- **Enabler for the follow-up** that sources bundled skills straight from the binary and
  retires the persistent `skills_system` root: once staging is a self-contained copy, the
  source needn't outlive the copy.

## 12. Amendment (2026-07-12): source bundled skills from the binary; retire the `skills_system` reconcile

This **reverses §2/§3/§4's core decision** — materializing bundled skills into a persistent,
reconciled `~/.afkd/skills_system` directory. Building on §11 (staging is now a
self-contained copy, so the source needn't outlive the run), bundled skills are sourced
**straight from the embed** and the persistent system tier is removed entirely.

- **The embed is a virtual lowest-precedence search root.** The engine's `SkillPrep`
  ([crates/engine/src/skills.rs](../../crates/engine/src/skills.rs)) gains an injected
  `BundledSkills` seam (the engine names no `include_dir!`). Resolution consults the
  embed *after* every physical root misses, so `skills_system` disappears as a search
  root while precedence is preserved exactly: **project → user `skills` → embed**. A
  bundled skill that resolves (and isn't overridden) is extracted **only then**, as a
  single skill, into the per-run scratch — no per-run extract-all, no on-disk reconcile.
  Host-requirement gathering (`build_services`, shared by `run` and `doctor`) reads a
  bundled skill's `requires-executables` from the embed's manifest text with **no disk
  write**, so `doctor` stays static/hermetic.

- **The `skills_system` tier, its reconcile/prune, and the ownership marker are deleted.**
  `bootstrap_into` ([crates/app/src/bootstrap.rs](../../crates/app/src/bootstrap.rs)) shrinks
  to: ensure `~/.afkd/skills`, fill-missing the config (further trimmed by §13 — the
  `skills` tier is no longer created either). There is no longer a directory afkd
  reconciles, so the staleness problem §1 raised is dissolved by removing the persistent
  copy rather than by reconciling it — the binary *is* the single source, always current.
  `SKILLS_SYSTEM_SUBDIR_LEAF` and the third search root are removed.

- **`afkd unpack-skills` replaces the passive inspect path.** Since bundled skills no longer
  land in a browsable directory, a new flat command
  (`crates/app/src/unpack.rs`) bulk-unpacks the **whole**
  bundled set into `~/.afkd/skills` on demand, with **git-clone semantics** (refuse unless
  the tier is absent or empty, so it never clobbers or mixes with existing user skills) and
  exec-bit preservation. The unpacked copies land in the override tier (root 2) and thus
  shadow the virtual embed root by the same precedence — no resolution change, it just
  works. This is also the explicit fork/customize path the two-tier design offered via
  "copy up one tier".

- **What's preserved from the original design:** precedence (§3), the user `skills` tier's
  never-touched guarantee (§2), and dev/installed parity (the embed is the single source in
  both). **What's dropped:** the persistent `skills_system` directory, its write-if-diff +
  prune reconcile (§4), the ownership marker (§5), and the §6 migration self-heal (moot with
  no system tier — a stale bundled copy a user left in `skills/` simply remains their
  override, as any override does).

---

## 13. Amendment (2026-07-20): the bootstrap no longer creates `~/.afkd/skills`

§12 left `bootstrap_into` ensuring the user tier `~/.afkd/skills`. That step is the last
vestige of a materialization that no longer happens: nothing writes into that tier any
more, so on every `run` afkd created a directory it then left **permanently empty**, and
recreated it silently if the user deleted it. **The bootstrap now creates only `~/.afkd/`
itself** (plus the fill-missing config seed); `~/.afkd/skills` comes into existence solely
when something puts content there — `afkd unpack-skills`, or the user dropping an override
by hand.

Nothing depended on the tier existing:

- **Resolution already tolerates a missing root.** Search root 1
  (`<service root>/.afkd/skills`) is never created by afkd and is routinely absent;
  `skill_prep_for` only *pushes* each root path and the engine probes
  `<root>/<name>/SKILL.md` through the `FileSystem` seam, so a missing root is an ordinary
  miss that falls through to the next root and then to the embed — no error, no warning.
  Root 2 is now simply the same normal case.
- **`afkd unpack-skills` creates its own tier.** Its git-clone guard explicitly handles the
  absent case (absent or empty ⇒ proceed) and calls its own `create_dir_all`.

**Unchanged:** precedence (project → user `skills` → embed), the user tier's never-touched
guarantee, `afkd unpack-skills`, the project-local search root, and the config seed. Per
[ADR-0069](0069-no-backward-compat-before-1.0.md) there is no cleanup step for an existing
empty `~/.afkd/skills` — it simply stays, unread.
