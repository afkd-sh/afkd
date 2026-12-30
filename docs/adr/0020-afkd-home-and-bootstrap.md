# ADR-0020 — The `~/.afkd/` user home: default config, run-time bootstrap, embedded assets

Status: accepted; **implemented**. The implementation spans three crates (`afkd-app`,
`afkd-cli`, `crates/xtask`) plus one new embedded template asset and the removal of
one dev-only build script. It changes **where the default config lives** and adds a
**first-run bootstrap**; it introduces no new DSL surface, no new port, and no new
vendor token.

**Builds on [ADR-0003](0003-env-and-cli.md)** (the CLI surface, the `afkd.conf`
default, the exit-code table), **[ADR-0017](0017-skill-resolution-and-linking.md)** (the
three skill search roots — this ADR retires root 3 and promotes root 2 from a passive
search path to an afkd-populated directory), **[ADR-0018](0018-run-config-path.md)**
(the optional positional `[PATH]` that overrides the default — unchanged here), and
**[ADR-0019](0019-afkd-runtime-namespace.md)** (the per-*project* `.afkd/` runtime
namespace — this ADR adds the parallel per-*user* `~/.afkd/` home).

Scope: makes `~/.afkd/` afkd's **user-level home directory** — the default location
of the main config and of the user's machine-local skills — and makes afkd **populate
it on first run** from assets embedded in the binary, without ever overwriting what is
already there.

---

## 1. Context

Four facts about the current state, all confirmed in the code (2026-06-24):

1. **The default config is CWD-relative.** `DEFAULT_CONFIG_NAME = "afkd.conf"`
   (`crates/app/src/lib.rs`) is a bare relative string; all three command modes
   (`run`/`validate`/`doctor`) fall back to it via `unwrap_or_else`
   (`crates/cli/src/main.rs`), and the config resolver also defaults its root to
   `afkd.conf` (`crates/config/src/resolve.rs`). Nothing consults `$HOME`. A user must
   `cd` into a directory that happens to contain `afkd.conf`, or pass an explicit path.

2. **`cargo xtask install` ships the skills tree beside the binary.** `install_core`
   (`crates/xtask/src/main.rs`) copies the binary to `~/.local/bin/afkd` **and** copies
   the repo `skills/` tree to `~/.local/bin/skills` — so that the exe-relative search root
   (root 3 below) resolves at `<exe dir>/skills`.

3. **There is no bootstrap.** `run_mode` goes straight to `afkd_app::load(&path)`. afkd
   never creates a config, never seeds a skills directory, and gives a first-time user
   nothing to start from.

4. **Skill resolution already searches `~/.afkd/skills` — but afkd never writes
   there.** `skill_prep_for` (`crates/app/src/lib.rs`) builds three ordered search roots
   (ADR-0017 §5):
   - root 1 — `<service root>/.afkd/skills` (project-local; a directory afkd *reads*,
     ADR-0019 §4);
   - root 2 — `~/.afkd/skills` (`USER_SKILLS_SUBDIR`; the user's machine-local skills);
   - root 3 — `<exe dir>/skills` (`bundled_skills_root`; what xtask populates today).

   So the **resolution** side already honours `~/.afkd/skills`, but the **install** side
   puts the bundled skills at the root-3 location instead. The two halves disagree.

Three smells fall out. The default config has no stable home, so afkd is awkward to run
from anywhere but a project directory. The bundled skills live beside the binary
(`~/.local/bin/skills`) — an odd place for user data, and one the install owns rather than
the user. And a first run produces no scaffolding at all.

One rule resolves all three: **`~/.afkd/` is afkd's user home.
The default config lives there, the user's skills live there, and afkd fills it in on
first run from assets baked into the binary — writing only what is missing, never
overwriting.**

This `~/.afkd/` (under `$HOME`) is the **per-user** sibling of ADR-0019's **per-project**
`.afkd/` (under a service root). They share the spelling and the "afkd's runtime area"
intent, at two different roots: project-scoped runtime artifacts under a repo's `.afkd/`,
user-scoped config + skills under `~/.afkd/`. This ADR does not change any ADR-0019 rule;
it adds the home-level peer.

---

## 2. Decision — the default config is `~/.afkd/afkd.conf`

The default main-config path becomes the **absolute** `~/.afkd/afkd.conf` (i.e.
`$HOME/.afkd/afkd.conf`), replacing the CWD-relative `afkd.conf`. This default is
shared by all three commands that locate a config — `run`, `validate`, and `doctor` —
exactly as the old relative default was. An explicit positional `[PATH]` (ADR-0018) still
overrides it for any of the three, unchanged.

```
afkd run                       → load + run  ~/.afkd/afkd.conf   (was: ./afkd.conf)
afkd validate                  → validate    ~/.afkd/afkd.conf
afkd doctor                    → doctor       ~/.afkd/afkd.conf
afkd run ./foo/myconf          → load + run  ./foo/myconf            (override, unchanged)
```

`$HOME` is resolved at run time; the path is no longer a compile-time constant. Because the
value is now `$HOME`-derived and absolute, `DEFAULT_CONFIG_NAME` (a `&'static str`) is
replaced by a small resolver that returns a `PathBuf` (see §7). When `$HOME` is unset, the
default cannot be formed: the command fails with a clear, structured error naming the
missing `$HOME` (the same shape xtask already uses for `~/.local/bin`), rather than
silently falling back to a relative path.

Why a fixed home and not a search up the directory tree: afkd is a long-running
supervisor a user installs once and starts from anywhere (a login shell, a unit file, a
cron line). A single well-known config location is what such a tool wants — there is no
per-project "current config" the way a linter has a per-repo ruleset. Project-specific
configs remain fully supported through the explicit `[PATH]` positional.

---

## 3. Decision — `run` bootstraps `~/.afkd/`, filling only what is missing

> **Amended by [ADR-0062](0062-two-tier-bundled-skills.md).** The fill-missing/never-overwrite
> rule below still governs `~/.afkd/afkd.conf`, but the bootstrap now creates **only**
> `~/.afkd/` itself: per ADR-0062 §13 it no longer creates `~/.afkd/skills`, which comes
> into existence solely when `afkd unpack-skills` or the user puts content there. And
> bundled skills are **no longer seeded to disk** at all: per
> its §12 amendment, they are sourced straight from the binary's embed at run time (a
> virtual lowest-precedence search root), so step 3 below ("seed each missing skill") is
> retired along with the `skills_system` reconcile tier its original §3/§4 proposed. A user
> who wants the bundled set on disk runs `afkd unpack-skills`.

Before loading the config, **and only for the `run` command**, afkd ensures its user home
exists and is seeded. The bootstrap is **idempotent and strictly additive — it never
overwrites anything**:

1. **Ensure the tree.** `create_dir_all` for `~/.afkd/` and `~/.afkd/skills/`.
2. **Seed the config if absent.** If `~/.afkd/afkd.conf` does **not** exist, write the
   embedded template (§5) to it. If it exists — even if the user has edited it, even if it
   is empty or malformed — leave it untouched.
3. **Seed each missing skill.** For every skill bundled in the binary (§4), if its
   destination directory `~/.afkd/skills/<name>/` does **not** exist, write the whole
   skill there (its `SKILL.md` and any helper scripts, with helper scripts made
   executable — see §7). If `~/.afkd/skills/<name>/` already exists, leave it entirely
   untouched — afkd does not reconcile, merge, or refresh its contents.

The granularity of "missing" is the **skill directory as a unit**, mirroring ADR-0017's
link model ("`link_skill` … never overwrites an existing leaf"). afkd either writes a
whole skill or leaves a present one wholly alone; it never partially populates a skill the
user may be editing.

**Why `run` only.** `validate` and `doctor` are read-only diagnostics (ADR-0010/0014):
they report on a config and a host without changing the machine. Seeding files is a
side effect that belongs to the act of *starting work*, so it is bound to `run`. A
consequence is honest: `afkd validate` on a machine that has never run afkd reports
the default config as missing (structured `ConfigError` → exit 1) — which is the correct
read-only answer ("there is no config here yet"), not a reason to make a diagnostic write
files. A user bootstraps by running `afkd run` once (or by writing the file themselves).

**Why fill-missing, never overwrite.** The user's config and skills are theirs. A bootstrap
that overwrote them would clobber edits on every start and make `~/.afkd/` unsafe to
customise. The cost is that bundled skills can go **stale**: once `~/.afkd/skills/<name>/`
exists, a newer binary's version of that skill is not propagated. This is accepted. A
future explicit refresh path (e.g. an `afkd sync`/`--refresh` command) is left as an open
question (§9); the default startup path must never destroy user state.

**Failure posture.** Bootstrap runs at the very top of `run`, before `load`. A genuine I/O
failure (e.g. `~/.afkd/` cannot be created) aborts the run with a structured error; afkd
does not proceed to load a config it just failed to seed. `$HOME` unset is such a failure
(§2). Within these bounds the step is best-effort per asset in the sense that an
already-present file is a no-op, not an error.

---

## 4. Decision — bundled assets are embedded in the binary

The bundled skills tree and the config template are **compiled into the `afkd` binary**
(`include_dir!`/`include_str!`), not shipped as files beside it. The bootstrap (§3) unpacks
them from the embed to `~/.afkd/`. The binary is therefore **self-contained**: a single
file is the entire install, and the bootstrap needs nothing on disk next to it.

This is the asset-source decision that makes §2/§3/§6 cohere. Once the skills are embedded
and bootstrapped into `~/.afkd/skills` (search root 2), there is no longer any reason for
the install to drop a `skills/` tree beside the binary (§6) or for a dev build script to
stage one into `target/` (below), and no reason to keep the exe-relative search root (§6).

**Dev/test parity.** Because the assets are embedded at compile time, `cargo run` and the
test binaries carry the same bundled skills the released binary does; bootstrap behaves
identically in dev and in an installed copy. This **removes the need for the dev-only build
script** `crates/cli/build.rs`, whose sole job was to copy `skills/` into `target/<profile>/`
so the old exe-relative root 3 resolved during development. With root 3 gone (§6) and the
tree embedded, that script is dead and is deleted.

**Embed source.** The embed reads the repo's existing `skills/` tree (currently the bundled
`trello/commenting` skill) and a new template asset (§5). The embedding crate is whichever
crate owns the bootstrap (`afkd-app`, per §7); the `include_dir!` path points at the repo
`skills/` directory and the `include_str!` path at the template asset co-located with the
embedder.

**Note for the implementer — executable bits.** `include_dir!` captures file *bytes*, not
Unix permission modes. The bundled `trello/commenting` skill carries an executable helper
(`comment.sh`), which today rides along via `fs::copy`'s mode-preservation in xtask/build.rs.
With embedding, the bootstrap must **re-apply the executable bit** to skill helper scripts
when it writes them (e.g. chmod `0o755` on `*.sh`, matching the convention the existing
copy paths preserve). A skill whose helper is not executable is broken, so this is part of
the bootstrap contract, not an afterthought.

---

## 5. Decision — the template is a self-contained, commented DSL walkthrough

The embedded template written to `~/.afkd/afkd.conf` on first run is a **single
self-contained file** that teaches the DSL through comments — a guided tour, not a terse
stub. Two concrete requirements:

- **Self-contained — no `include`.** The current `examples/afkd.conf` pulls agents in via
  `include "agents.conf"`; the template must **inline** its agent definitions instead, so a
  freshly bootstrapped `~/.afkd/afkd.conf` is complete on its own with no second file to
  ship or seed. (The repo's `examples/` split stays as is; it is documentation, not the
  template source.)
- **Commented walkthrough.** Every construct carries explanatory comments in the spirit of
  the existing `examples/afkd.conf` and `examples/agents.conf` — what the block is, what
  each key does, and the default when a key is omitted. It should cover, at minimum: an
  `agent` (worker block: `model`/`effort`/`permission_mode`/`skills`/`tools`/`allowed_tools`/
  `disallowed_tools`, with defaults noted), a `workflow` (with `in_sandbox`, `in_worktree`,
  `repeat`/`if`/`break`, and a call-site `worker { … }` override), a `sandbox` policy
  (`network`, `read_only`/`read_write`, absolute-path requirement), and a `service`
  (`root`, a `trigger`, the `init`/`on_trigger`/`cleanup` lifecycle trio). Showing the
  several trigger kinds (`trello`, `interval`, `daily`, `hourly`, `watch`) as the examples
  do is desirable so the walkthrough is a complete reference.

**First-run behaviour of the template.** The template is **structurally valid** — so a user
can immediately `afkd validate` (or `doctor`) against the freshly bootstrapped file and
get a clean structural pass — but its externally-bound values (credentials, board URLs,
absolute paths) are obvious `REPLACE_ME`/placeholder spellings, exactly as
`examples/afkd.conf` already uses. The template is documentation the user edits before a
real `run` does useful work; afkd does not pretend the placeholders are live. (Whether the
sample service should ship commented-out so a first bare `afkd run` is an explicit
"edit your config" no-op, versus active-with-placeholders, is a small UX choice left to the
implementer; either satisfies "valid, commented, self-contained.")

---

## 6. Decision — `cargo xtask install` installs the binary only; the exe-relative skill root is dropped

Two coupled simplifications, both consequences of §3/§4:

- **xtask is binary-only.** `cargo xtask install` builds and copies **only** the `afkd`
  binary to `~/.local/bin/` (and keeps its `$PATH` hint). It no longer copies a `skills/`
  tree beside the binary. The skills-install step of `install_core`, the `skills_src`
  plumbing it threads, and the skills half of the xtask helpers/tests are removed. The skills
  reach the user through the run-time bootstrap (§3) into `~/.afkd/skills`, not through the
  installer.

- **Search root 3 (exe-relative) is removed.** With nothing populating `<exe dir>/skills`,
  the third skill search root (`bundled_skills_root` / `BUNDLED_SKILLS_SUBDIR`) is dead and
  is deleted from `skill_prep_for`. Skill resolution keeps the two remaining roots
  (ADR-0017 §5), in order:
  1. `<service root>/.afkd/skills` — project-local (root 1, unchanged);
  2. `~/.afkd/skills` — the user's machine-local skills, now afkd-populated by the
     bootstrap (root 2, unchanged in *location* — its contents simply come from the bootstrap
     instead of being assumed pre-existing).

  Bundled skills are thus reachable via root 2 (afkd wrote them there), so dropping root 3
  loses no resolving power. The precedence is preserved: a project-local skill of the same
  name still shadows the user's, which the implementer should keep when removing root 3.

---

## 7. Separation of concerns

- **Orchestration lives in `afkd-app`, not the CLI.** The bootstrap (filesystem effects +
  unpacking embedded assets) and the default-path resolver are app concerns; the CLI stays
  route + render (ADR-0018's invariant). Concretely: `afkd-app` exposes a
  `default_config_path()` (returns the absolute `~/.afkd/afkd.conf`, or a structured
  "HOME unset" error) and a `bootstrap_home()` (the §3 fill-missing step, including the
  embed). `run_mode` in the CLI acquires the single-instance lock **first**, then calls
  `bootstrap_home()` under that lock, then resolves the default with
  `unwrap_or_else(default_config_path)` — so a start refused because another afkd already
  holds the home lock never bootstraps (it is a no-op on `~/.afkd/`, not seeding the config
  template or the skills tier the running daemon owns). `validate_mode`/`doctor_mode` resolve the same
  default but do **not** call `bootstrap_home()`. The CLI gains no `$HOME` knowledge, no
  asset knowledge, and no vendor knowledge.
- **The embed and the asset bytes live with the bootstrap.** The crate that owns
  `bootstrap_home()` owns the `include_dir!`/`include_str!` and the executable-bit fix-up
  (§4). The engine's skill *resolution* (`crates/engine/src/skills.rs`) is untouched: it
  still resolves names against the roots `skill_prep_for` hands it — that function simply
  hands it two roots now instead of three.
- **No DSL, port, or sandbox-algebra change.** The config grammar, the worker/provider
  model, the confinement port, and the exit-code table are all unchanged. The only behavioural
  changes are *which file* the default names and *that `run` seeds a directory first*.
- **`$HOME` resolution is shared, not duplicated.** `afkd-app` already has `home_dir()`
  (`$HOME`, no XDG); both `default_config_path()` and `bootstrap_home()` reuse it.
  > **Amended 2026-08-19 by [ADR-0075](0075-xdg-base-directories.md).** The "no XDG"
  > clause records a rule ADR-0075 **reversed** and is no longer binding. `home_dir()` is
  > gone, replaced by three per-family resolvers (`config_dir`/`state_dir`/`data_dir`)
  > over one four-step precedence; the sharing property this bullet asserts is stronger than before —
  > all five environment variables are now read in exactly one function. xtask keeps its own `install_dir()` (`~/.local/bin`) — that is
  the installer's separate concern and is not merged.

---

## 8. Consequences

- **afkd runs from anywhere.** `afkd run` with no arguments finds its config at a fixed,
  documented `~/.afkd/afkd.conf` regardless of CWD — what a once-installed supervisor
  wants. Per-project configs remain available via the explicit `[PATH]` (ADR-0018).
- **First run scaffolds itself.** A new user runs `afkd run` once and gets a commented,
  editable config plus the bundled skills, with no manual setup and no `cd` dance.
- **User state is safe.** Because bootstrap only ever writes what is missing, repeated starts
  never clobber an edited config or a customised/added skill. The price is staleness of
  bundled skills after the first seed (§3), accepted, with refresh deferred (§9).
- **The install is one file.** Embedding (§4) makes `cargo xtask install` a single-artifact
  copy; there is no skills tree to keep in sync beside the binary, and the dev-only
  `crates/cli/build.rs` staging script is deleted.
- **The skill search path is simpler and consistent.** Two roots (project, then user) instead
  of three; the install and the resolver now agree on where bundled skills live
  (`~/.afkd/skills`), ending the §1 disagreement.
- **`~/.afkd/` is the user-level peer of `.afkd/`.** afkd now owns a per-user home
  alongside the per-project runtime namespace (ADR-0019), with the same "afkd's area"
  intent at the `$HOME` root.
- **Cost.** A new `bootstrap_home()` + `default_config_path()` in `afkd-app` (with the
  embed and the chmod fix-up), the three CLI default-resolution sites + the one
  bootstrap call, the removal of the xtask skills step and its tests, the removal of
  `bundled_skills_root`/root 3, the deletion of `crates/cli/build.rs`, and one new template
  asset. No port, DSL, or sandbox-algebra change; no config breaks.

---

## 9. Open questions

> **Amended 2026-08-19 by [ADR-0075](0075-xdg-base-directories.md) — the `$AFKD_HOME`
> override is no longer an open question, and the location it anchors has moved.** The
> `$HOME`-less-environments bullet below asks "whether any supported deployment … needs an
> alternative anchor (an `AFKD_HOME` override)". It was **answered yes** long before
> ADR-0075 (the override shipped, and the README, `docs/configuration.md` and the e2e suite
> all documented it) and is now settled in the record: `$AFKD_HOME` exists, and it names
> **afkd's own directory**, used verbatim, rather than standing in for `$HOME`. The default
> it overrides is no longer `<home>/.afkd/afkd.conf` either but the XDG split's
> `~/.config/afkd/afkd.conf`, with state and run trees in their own directories. Read that
> bullet as history, not as a question still open.

- **Refreshing stale bundled skills.** *Resolved by [ADR-0062](0062-two-tier-bundled-skills.md).*
  §3 never overwrites, so a binary upgrade does not propagate a newer bundled skill into an
  existing `~/.afkd/skills/<name>/`. Rather than the opt-in `afkd sync`/`run --refresh-skills`
  once imagined here, ADR-0062 splits the location in two: `~/.afkd/skills` stays the user's
  (this §3 rule unchanged) and a new afkd-owned `~/.afkd/skills_system` is **reconciled to the
  embed on every run**, so the refresh is automatic and never clobbers user state.
- **Directory-valued default / `run .`.** ADR-0018 already defers letting `[PATH]` name a
  *directory* (resolving to the `afkd.conf` inside it). That interacts with this ADR's
  fixed home but is orthogonal and stays deferred.
- **`$HOME`-less environments.** §2 makes a missing `$HOME` a hard error for the default
  path. Whether any supported deployment (a minimal unit file, a container) needs an
  alternative anchor (an `AFKD_HOME` override) is left open; today the explicit `[PATH]`
  positional is the escape hatch.
- **Config template drift.** The embedded template and the `examples/` files now describe the
  DSL in two places; keeping them in lock-step is a documentation-maintenance concern, not a
  correctness one. Whether to generate one from the other is deferred.
