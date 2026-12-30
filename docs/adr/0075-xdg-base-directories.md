# ADR-0075 — afkd's files split across the XDG base directories; `$AFKD_HOME` names afkd's own directory

Status: accepted. 2026-08-19. Replaces the single `~/.afkd` dotfolder with the XDG
base-directory split — config in `~/.config/afkd`, state in `~/.local/state/afkd`, data in
`~/.local/share/afkd` — resolved by three per-family anchors that read the environment in
exactly one place. `$AFKD_HOME` survives as the collapse-everything-flat override, but its
meaning changes: it names **afkd's own directory**, used verbatim, not a `$HOME`
substitute. The control socket de-stutters to `sock`. **Corrected the same day** — see the
note below: the data family is retired, so afkd owns two directories and the run corpus
lives in state.

**This record withdraws a standing rule.** "No XDG vocabulary" is written into
[ADR-0017](0017-skill-resolution-and-linking.md) §5,
[ADR-0020](0020-afkd-home-and-bootstrap.md) §7 and
[ADR-0060](0060-client-server-split-and-afkd-top.md)'s location paragraph. It is
reversed: the split is the idiomatic default for a new linux tool today, and it gives
backups and cleanup an obvious answer. Those three lines are **no longer binding**;
each carries an amendment blockquote pointing here.

**No migration** ([ADR-0069](0069-no-backward-compat-before-1.0.md)): nothing reads
`~/.afkd`, nothing renames it, and a start that finds no config in the new place seeds a
fresh template. There is no release and no installed base; an existing directory is moved
by hand.

> **Corrected 2026-08-19 — the data family is retired; the run corpus is history and
> lives in state.** This record landed earlier the same day, with no installed base, so
> the correction is made in place rather than in a superseding record. `$XDG_DATA_HOME`
> is no longer read and `~/.local/share/afkd` no longer exists: afkd owns **two**
> directories, config and state.
>
> The reason is that the data family had exactly one tenant and that tenant is
> **history**. A run dir holds `run.log`, `trace.jsonl` and the scratch dir — a
> transcript of what afkd did — and the XDG spec files precisely that under
> `$XDG_STATE_HOME`: *"state data that should persist between (application) restarts …
> It may contain: actions history (logs, history, recently used files)"*.
> `$XDG_DATA_HOME` is for user-specific **data files**, which afkd's work product is not:
> that lands in git commits, PRs and Trello cards. Keeping the split filed one kind of
> artifact under two families on size alone, with `daemon.log` in state and `run.log` —
> the same transcript at a finer grain — in data.
>
> The one capability the third family bought is **relocating the corpus by itself**, and
> that is already bought: the top-level **`runs_dir "<path>"`** directive overrides the
> runs base wholesale, ahead of every anchor, per-config and absolute. Under the packaged
> unit the distinction never existed at all — `AFKD_HOME=/var/lib/afkd` collapses
> everything flat (§3).
>
> §5's refusal of `$XDG_RUNTIME_DIR` for `sock`/`lock` is untouched: its three grounds
> (uid-keyed vs. directory-keyed `flock`, absent under `User=afkd`, a fourth placement
> rule) all still hold. §§1, 2 and 6 below and the Consequences are corrected in place;
> the historical literals in the Context above are left exactly as they were written.

## Context

afkd kept every file it owned in one dotfolder and reached it through one anchor:
`home_dir()` resolved `$AFKD_HOME` else `$HOME`, and every home-anchored path joined the
`.afkd` leaf onto it. The layout that gave:

```
~/.afkd/
  afkd.conf             config   seeded by bootstrap, never overwritten
  conf/                 config   the user's own included fragments (not an afkd concept)
  skills/               config   user skills, `unpack-skills` target
  lock                  runtime  pid-stamped flock, ADR-0058
  afkd.sock             runtime  control socket, ADR-0060
  status.json           state    ADR-0059
  claims.json           state    ADR-0059
  codex-sessions.json   state    ADR-0067
  daemon.log[.old]      log      ADR-0065
  runs/                 data     unbounded
```

Four kinds of file in one directory: what the operator writes, what afkd rewrites every few
seconds, a live socket and a pid lock, and an unbounded pile of run trees. Nothing told a
backup tool, a recursive delete, or a reader which was which.

**`$AFKD_HOME` named the wrong thing.** It stood in for `$HOME`, so `AFKD_HOME=/srv/afkd`
yielded `/srv/afkd/.afkd/afkd.conf` — a dotfolder nested inside a directory whose only
purpose was to be afkd's. The packaged unit showed the cost: it pinned
`Environment=HOME=/var/lib/afkd`, so the service account's own state directory contained a
hidden `.afkd/`. The framing was not honest inside the process either — the codex provider
reads `~/.codex` from the **real** `$HOME` (`crates/codex/src/home.rs`) and never sees
`$AFKD_HOME`.

**The record contradicted the code.** ADR-0020 §9 still listed the override as an *open
question* — "whether any supported deployment … needs an alternative anchor (an `AFKD_HOME`
override) is left open" — while the resolver, the README, `docs/configuration.md`,
`llms.txt` and the e2e suite all treated it as decided.

## Decision

### 1. Two directories, one per XDG family

*(Corrected 2026-08-19: the `data` row is retired and its `runs/` moved into state — see
the head note. The table as it now stands:)*

| family | variable honoured | default | contents |
|---|---|---|---|
| config | `$XDG_CONFIG_HOME/afkd` | `$HOME/.config/afkd` | `daemon.afk` and its packages (a v1 `afkd.conf` and included fragments until v1 is deleted), `skills/` |
| state | `$XDG_STATE_HOME/afkd` | `$HOME/.local/state/afkd` | `lock`, `sock`, `status.json`, `claims.json`, `codex-sessions.json`, `daemon.log[.old]`, `runs/<service>/<run>/…` |

One resolver per family (`paths::config_dir`, `state_dir`), each returning **afkd's
directory for that family directly**. No call site joins a leaf onto an anchor any
more, which is what makes the flat override of §2 fall out for free rather than being a
second code path at every site.

### 2. Precedence — four steps, identical for both families

1. `$AFKD_HOME` set, non-blank and **absolute** → that path **verbatim**, for both
   families. No `afkd` leaf, no dot-directory nested inside it.
2. else the family's own `$XDG_*_HOME`, set, non-blank and **absolute** → `<that>/afkd`,
   relocating that family alone.
3. else `$HOME`, set and non-blank → the family's default from the table.
4. else `HomeUnset` — the existing structured fault, unchanged in shape, now carrying a
   `Family` so the message can name the directory it failed to resolve.

A **relative** `$AFKD_HOME`/`$XDG_*_HOME` counts as unset and falls through: the XDG spec
requires it, and it is the same defensive rule the blank check already applied. (This is a
behaviour change for a relative `$AFKD_HOME`, which was honoured before; there is no
release and no installed base.) `$HOME` keeps only the blank rule — it is not required to be
absolute, as before. All five variables are read in exactly one function, `family_dir`.

### 3. `$AFKD_HOME` names afkd's directory itself

Setting it collapses all three families into that one directory, flat:

```
AFKD_HOME=/srv/x   →   /srv/x/afkd.conf   /srv/x/skills/   /srv/x/sock
                       /srv/x/lock        /srv/x/status.json
                       /srv/x/runs/<service>/<run>/…
```

It is not a convenience. The parallel e2e suite runs several daemons under one uid with
different homes, and the packaged unit wants one `StateDirectory` — each needs **one** knob,
not three. `packaging/afkd.service` accordingly swaps `Environment=HOME=/var/lib/afkd` for
`Environment=AFKD_HOME=/var/lib/afkd`; a deployment whose worker is codex must still set
`HOME=` too, because the codex provider reads the real `$HOME` regardless of afkd's anchors.

### 4. The socket de-stutters: `sock`

[ADR-0060](0060-client-server-split-and-afkd-top.md)'s naming rule justified the `afkd.`
stem by saying the name is read *outside* `.afkd/` — in `ss -lx` / `lsof`, in the no-daemon
refusal, and in the `socket bound: path=` log line — where the old dotfolder gave the reader
no context. **That premise is dead.** In every shape the split produces, the containing
directory is literally named `afkd` (or is afkd's own flat `$AFKD_HOME`), and all four of
those readers show the **full path**, never the bare leaf. So the socket de-stutters like
the state files beside it.

`afkd.conf` **keeps** its stem: it is typed on the command line as an explicit `[PATH]`, the
one case where the leaf really does travel without its directory. The stem rule therefore
has exactly one member left. The other state filenames are already de-stuttered and do not
change.

### 5. The socket stays with the state files — still not `$XDG_RUNTIME_DIR`

ADR-0060 rejected `$XDG_RUNTIME_DIR` on three grounds and **all three still hold**:

- It is keyed by **uid** while afkd's mutual exclusion is a `flock` keyed by **directory**
  (`acquire_instance_lock_at`), so two daemons under one uid with different homes would
  collide on one `/run/user/N/sock` — which the parallel e2e suite does deliberately.
- It does not exist under the packaged unit (`User=afkd`, no PAM session), which would then
  need a `RuntimeDirectory=`.
- It is a fourth placement rule where three already answer every case.

It also keeps a property the code quietly relies on: the run lock's `create_dir_all` and the
daemon log's are what bring the **state** directory into existence before the socket binds
and the first `status.json` is written. No new `create_dir_all` is needed anywhere, and no
directory is created that would sit empty — `bootstrap_into` creates the **config** directory
only, and the run-dir writer creates the data one.

### 6. The project-relative `.afkd/` does not move

[ADR-0019](0019-afkd-runtime-namespace.md)'s per-project namespace — `WORKTREE_DIR`,
`PROJECT_SKILLS_SUBDIR` (`<service root>/.afkd/skills`), and `runs_base`'s
`<service_root>/.afkd/runs` fallback for a config loaded with no anchor at all — is a
**different** directory that hangs off the project tree, not off afkd's home. It keeps its
dot-directory and its spelling.

The one constant that conflated them is split so they cannot drift together again:
`PROJECT_RUNS_SUBDIR` (`".afkd/runs"`, the ADR-0019 fallback) and `paths::RUNS_LEAF`
(`"runs"`, joined onto the **state** dir — corrected 2026-08-19 from the retired data
dir; the corpus is history, and `runs_dir` is how it relocates alone). They share no
spelling, so a wrong choice is visible at the call site rather than hiding behind a
string match.

### 7. There is no `conf/`

Nothing in afkd creates, names or searches a `conf/`: an `include` target resolves relative
to the **referencing file**, so such a directory exists only because an `afkd.conf`
says `include "conf/…"`. In the new layout the fragments sit directly in the config
directory beside `afkd.conf`, with the prefix dropped from those `include` lines. Nothing to
implement — but no `conf/` appears in the docs, the seeded template, the fixtures, or this
record.

## Consequences

- **Every `HomeUnset` message changes.** Five distinct fault types (`DefaultConfigPathError`,
  `BootstrapError`, `UnpackSkillsError`, `InstanceLockError`, `TraceReadError`) share one
  opening sentence — the three anchors for that family, `$AFKD_HOME` described as **afkd's
  own directory**, and the directory that could not be resolved — plus their own one-clause
  tail ("to seed it", "to lock", …). They still render on the one config banner, exit 1.
- **`runs_dir` is unchanged.** It still overrides the runs base wholesale, ahead of every
  anchor, used verbatim without the `runs` leaf.
- **The test suite must clear all four variables** (corrected 2026-08-19 from five, with
  `$XDG_DATA_HOME` retired). A `$HOME`-pinned fixture that leaves
  `$XDG_STATE_HOME` set writes outside its temp dir. `common::clear_layout_env` and
  `cli.rs`'s `clear_anchors` are the single place each test crate lists them; every spawn
  routes through one of the two.
- **Three durable guards keep the sweep swept** (`crates/cli/tests/config_manuals.rs`): no
  home-anchored `.afkd` literal, no `afkd.sock`, and — added 2026-08-19 — no
  `.local/share/afkd` or `XDG_DATA_HOME`, survives outside a named carve-out. The
  carve-out is the **historical record** — `docs/adr/`, `docs/archive/`,
  `docs/architecture-review.md` — whose bodies keep the literals that were true when they
  were written; rewriting them would falsify the record they exist to keep. ADR-0060 in
  particular keeps all twelve of its `afkd.sock` mentions and gets an amendment blockquote,
  never a rewrite.
- **An existing directory is moved by hand**, with the daemon stopped:
  `~/.afkd` → `~/.config/afkd`; the `conf/` contents lifted up one level with that prefix
  dropped from the `include` lines; `runs/` → `~/.local/state/afkd/runs`; `status.json`,
  `claims.json`, `codex-sessions.json` and the daemon logs → `~/.local/state/afkd/`; the
  stale `lock` and `afkd.sock` deleted (both are recreated on start). Absolute run paths in
  `status.json` are stale after the move and are rebuilt on the next start; nothing else on
  disk carries an absolute afkd path.
- **`$XDG_CACHE_HOME` is not used.** Two families, two variables (corrected 2026-08-19);
  afkd owns no cache — and no user data either, which is why `$XDG_DATA_HOME` went with
  it.
