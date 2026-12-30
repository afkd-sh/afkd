# ADR-0050 — Traceable runs: persistent per-run scratch under `<root>/.afkd/` + file logs

Status: accepted. Additive — moves the per-run scratch anchor and adds a per-run
file log; no existing config breaks, and the change is invisible to a run until you
go looking for its inspectable artifacts on disk.

**Extends [ADR-0019](0019-afkd-runtime-namespace.md)** (the `.afkd/` runtime
namespace) and reuses the scratch-minting seams of
**[ADR-0024](0024-interactive-tui-dashboard.md)** / **[ADR-0027](0027-log-capture-seam.md)**
(the `LogSink`/`StampingSink` capture boundary). The `.afkd/worktrees/` sibling
([ADR-0019](0019-afkd-runtime-namespace.md), the `WORKTREE_DIR` const,
`crates/system/src/worktree.rs:25`) already puts afkd-owned per-run artifacts under
`<root>/.afkd/`, so this is a new sibling under an existing namespace, not a new
convention. The only genuinely new machinery is the anchor move, a file-`LogSink`
tee, and the run-name grammar.

This record settles the design so the implementation has nothing left to
invent. It describes the touch points but implements none of them (docs-only).

---

## 1. Context

Today a per-run scratch dir lives at
`std::env::temp_dir()/afkd/<service>/<token>` — `scratch_root`
(`crates/app/src/lib.rs:1502`) returns `temp_dir()/afkd/<service>`, and each fire
joins a per-run leaf onto it. That leaf is **opaque and shape-split**: keyless runs
(interval/daily/hourly/watch/monthly) get `format!("{prefix}-{n}")` where
`prefix = sanitize(service_name)` — i.e. `<service>-<n>`
(`crates/system/src/service.rs:287`) — while the forge/trello runs get
`format!("{}-{n}", sanitize(&key))` — i.e. `sanitize(unit_key)-<n>` (§5). The dir is
`$AFKD_SCRATCH_DIR`: it holds `task/README.md`, `plan.md`, the `*.ok` markers, and
`claude-plugin/`.

Two properties make these runs untraceable:

- **Ephemeral.** `temp_dir()` is tmpfs-backed on a typical host, so the whole scratch
  tree is reaped on reboot. A run's workspace does not survive the machine.
- **No persisted transcript.** The run's log streamed to the console or the TUI ring
  ([ADR-0027](0027-log-capture-seam.md)/[ADR-0024](0024-interactive-tui-dashboard.md))
  and is then gone. A finished run leaves nothing to read back: no record of what the
  agent saw, did, or failed on.

The goal is **traceable runs**: give every run a persistent scratch dir plus a
persisted file log, so a completed (or failed) run can be inspected after the fact.

---

## 2. Location — move the anchor to `<root>/.afkd/runs/`

Move the per-run scratch anchor out of `std::env::temp_dir()/afkd/<service>/` and
into **`<root>/.afkd/runs/`**, gitignored (`.gitignore:8` already ignores `.afkd/`).

The anchor is the service's **declared `root`** (`work_dir`), explicitly **not** the
per-run worktree copy. A worktree service copies its tree per fire and tears the copy
down at run end (`self.worktrees.teardown(worktree)`, `crates/engine/src/interp.rs:747`);
anchoring the run log inside that copy would delete the log with the copy. The scratch
area already lives outside any worktree copy today (`interp.rs:346`), and this record
keeps that invariant — the log rides the durable `root`, not the disposable copy.

This is the `.afkd/worktrees/` precedent one namespace over: the `WORKTREE_DIR =
".afkd/worktrees"` const (`crates/system/src/worktree.rs:25`,
[ADR-0019](0019-afkd-runtime-namespace.md) §2/§3) already anchors afkd-owned per-run
artifacts under `<root>/.afkd/`. `runs/` is just another `.afkd/` child, a named peer
of `worktrees/` — the per-run dirs go under `<root>/.afkd/runs/`, not directly under
`<root>/.afkd/`, so they sit beside `worktrees/` rather than littering the `.afkd/`
root.

**Amendment (2026-07-25) — the `persist_runs` opt-out returns to `temp_dir()`.** This
section's move is now **scoped to the default**. A service that sets `persist_runs
false` is saying exactly what §1 called the ephemeral property — *it does not want its
successful runs inspectable* — so its live scratch goes back to the pre-0050 anchor:
`std::env::temp_dir()/afkd/runs/<service>/<stamp>/` (`ephemeral_scratch_root`,
`crates/app/src/lib.rs`). `temp_dir()` honours `$TMPDIR`, so a host that wants a
ramdisk points that at one; there is no directive for it. The persistent per-service
root is then never created for such a service at all, which is the point — before this
the dir appeared under `<home>/.afkd/runs/<service>/` for the whole run and was merely
deleted again at run end.

The §1 tradeoff is bought back for the case that needs it: a **faulted** opted-out run
is not left in volatile temp but **relocated** onto the persistent base (`runs_dir`
when configured, else `<home>/.afkd/runs/<service>/<stamp>/`) — `run.log` and
`trace.jsonl` included — so a failure stays traceable in the one place this record made
people look. Temp and the persistent tree are different devices, so that relocation is
a recursive copy-then-remove, not a `rename`. A **successful** opted-out run is still
reaped eagerly at run end rather than waiting on a reboot the host may never see. The
rest of this record — the per-run dir, `run.log`, `trace.jsonl`, and the §5 naming
grammar — is unchanged and path-agnostic; only the base differs. The vendor
`CallerPrepared` triggers are untouched (they mint and own their own dirs) — superseded
2026-09-28, see the §7 amendment.

**Amendment (2026-10-30) — `on_fail` is the default.** The opt-out above, spelled
`keep_runs on_fail` since the v2 language, is now what a service with no `keep_runs`
gets. Kept clean runs, builds included, had filled a host's disk, and a clean run's record
is its commit, its PR and its issue; a failed run is the one worth reading. So a clean
run's dir is deleted and a failed or parked one is moved onto the persistent base, as
above, and `keep_runs always` opts back in to keeping every run.

---

## 3. Per-run dir + its `run.log` (amended)

Every run gets two artifacts under `<root>/.afkd/runs/<service-name>/` (the
per-service segment is fork 2, §6b):

- **`<run-name>/`** — the per-run dir. This is `$AFKD_SCRATCH_DIR`, the **agent
  workspace**: `task/README.md`, `plan.md`, the `*.ok` markers, `claude-plugin/`. Unchanged
  in content from today; only its anchor moved (§2) and its name is now the §5
  grammar. A confined step reaches it through `read_write "@{run:scratch_dir}"`, a
  spawn-resolved late-bound ref that loading adds to every sandbox, so no sandbox lists
  it (ADR-0011 §4.3, its 2026-10-31 amendment): the scratch dir was once a structural
  `granted_dir` auto-bound read-write, and is now bound as a policy path instead.
- ~~**`<run-name>.log`** — an **afkd-owned sibling**, **not** nested inside the scratch
  dir. Keeping the log a sibling (rather than `<run-name>/afkd.log`) means the agent
  workspace stays clean and the agent can neither see nor clobber the transcript afkd
  is writing about it.~~

~~So a single run yields the pair
`<root>/.afkd/runs/<service>/260708-090000-issue-42-1/` and
`<root>/.afkd/runs/<service>/260708-090000-issue-42-1.log`.~~

**Amendment (2026-07-10) — the log moves inside the run dir as `run.log`.** The struck
bullet above chose the sibling deliberately, and this reverses that choice. The
transcript is now **`<run-name>/run.log`**, an afkd-owned file **inside** the per-run
dir, named for what it is rather than repeating the run name the dir already carries
(timestamp, kind/id, attempt).

So a single run yields one directory,
`<root>/.afkd/runs/<service>/260708-090000-issue-42-1/`, holding both the agent's
workspace and that run's `run.log`.

The property surrendered is exactly the one the sibling bought: **the agent can now see
and clobber the transcript afkd is writing about it**, and the workspace it is handed is
no longer purely its own. The trade is re-taken because *one run, one dir* is worth
more: the two halves of a run no longer sit apart, a run is copied, archived, or deleted
as a single path, and the long `<run-name>.log` spelling — the run name repeated beside
itself — goes away. `run.log` is a **reserved** name in a run dir; no agent artifact may
claim it, which is what the per-crate `RUN_LOG_FILE` const records.

The rest of this ADR's contract is untouched: the log's lifetime is still per-run (§4),
it is still opened at the same seam that mints the dir (§4), and the naming grammar (§5)
still names dirs only.

**Amendment (2026-07-14) — a second per-run artifact, `trace.jsonl`.** The run-trace
seam ([ADR-0068](0068-run-trace-seam-and-run-tree.md)) writes a fire's node
tree — `workflow ▸ agent ▸ cmd` — into a second afkd-owned file **inside** the per-run
dir, `<run-name>/trace.jsonl`: one `TraceEvent` per line, JSON, projected by the
`JsonlTraceSink` beside `JsonSink` in `crates/engine/src/log.rs` (serializer-free, so the
engine's `trace.rs` names none). It sits under the **same gate as `run.log`** — one
supervised fire, one run dir, both files — and is armed and cleared at the same
dir-minting seam (`install_trace` beside `install_run_log`, `crates/system/src/service.rs`).
So a run now yields one directory holding the agent's workspace, that run's `run.log`, and
its `trace.jsonl`. Two differences from `run.log`: it is **opened lazily**, on the first
node the fire opens, so a fire that opens none leaves no empty file; and, like `run.log`,
it is **reserved** — no agent artifact may claim the name, recorded in the per-crate
`TRACE_FILE` const.

**Boundary note.** The writer currently mounts on the keyless `PerRunSubdir` path
(interval/daily/hourly/watch/monthly and manual `t`) — the `install_trace` seam lives in
`crates/system/src/service.rs`, exactly where `install_run_log` does. The vendor/forge
`CallerPrepared` triggers open their own `run.log` at their own dir-mint seam and do not
yet write a `trace.jsonl`; that is a mechanical follow-up (a `forge` sibling installer
threading the sink through). So the "one `run.log` ⇒ one `trace.jsonl`" invariant holds
today for every keyless trigger.

---

## 4. File logging — a per-run tee off the existing `LogSink` seam

The transcript is written by adding a **file `LogSink`** as a **tee** off the existing
capture seam (`crates/engine/src/log.rs`: the `LogSink` trait at `log.rs:55`;
`StampingSink` at `log.rs:121` already prefixes each physical line with the civil-time
stamp). No new logging machinery — a small decorator on the trait afkd already fans
output through.

**The file is per-run, not per-service — this is the design point to get right.** The
sink minted at wiring is *per service*: one `Arc<dyn LogSink>` wrapped once by
`StampingSink` before it fans out to every consumer. But the contract is a **per-run**
file (§3), so a static per-service file handle is the wrong lifetime — it would smear
every run's lines into one file, or need re-pointing each fire.

Decision: the per-run `.log` is opened at **the same seam that mints the per-run
scratch dir** (§5) — the `PerRunSubdir` arm (`crates/system/src/service.rs:285`) for
keyless/manual runs, and each vendor kind-bearing trigger leaf for the forge/trello
runs — and closed at run end. The tee is a small `LogSink` decorator constructed per
fire — conceptually `TeeSink { primary: <the per-service sink>, file: <this run's file
writer> }` — threaded onto the per-run context as that run's sink, so each line fans
out to both the service's primary destination (console/TUI ring) **and** that run's
own file. The file writer is dropped when the per-run context is, closing the handle
at run end. The per-service `StampingSink` still wraps the whole thing once, so the
file lines carry the same `yymmdd hh:mm:ss.sss` stamp as everything else.

~~**Headless / service path only.** The interactive TUI capture
([ADR-0024](0024-interactive-tui-dashboard.md)) is orthogonal and unchanged — the file
tee rides the run's sink on the headless drive path, not the TUI ring.~~

**Amendment (2026-07-09) — the tee rides the interactive path.** The struck paragraph
above (and the "the per-service `StampingSink` still wraps the whole thing" sentence
before it) described a composition that composed into a **dead path**:
[ADR-0024](0024-interactive-tui-dashboard.md) had already removed the headless
streaming run mode, so "headless / service path only" meant *no path at all*. As
shipped, every consumer of the tee short-circuited on `run_log: None` and no run ever
wrote a `.log`. Three corrections, none of which change §3's on-disk contract:

- **The tee is minted on the run path**, which — since ADR-0024 — is the interactive
  (`-i`) path and nothing else. Only the hermetic `validate`/`doctor` build, which
  constructs a trigger to read its warnings and drops it without ever firing, runs
  tee-less; that keeps `validate` static (it touches no filesystem).
- **The tee stamps its own file branch**, rather than sitting below a shared
  `StampingSink`. `StampingSink` *rewrites* the bytes it forwards, so anything beneath
  it — including the TUI's `ChannelLogSink` — receives the rendered stamp as line text.
  The TUI already renders a time stamp from the structured `StampTime` it attaches
  ([ADR-0042](0042-redesign-log-line-format.md)), so a shared decorator would
  double-stamp the ring. The tee therefore fans the line **raw** to the primary and a
  **stamped** copy to the file: `RunFileTee { primary, StampingSink(clock, file) }`. A
  `.log` line keeps exactly the `yymmdd hh:mm:ss.sss` prefix and the per-physical-line
  split this section promised.
- **The `.log` carries no `[service]` label.** The line prefix is applied far upstream
  of the sink, and ADR-0042 renders it empty under `-i` — the only surface that now
  writes a file. Accepted: the file lives at `.afkd/runs/<service>/<token>/run.log`, so
  the path already names the service.

**Amendment (2026-07-12) — the tee also rides the headless run path.** The first
amendment's "the interactive (`-i`) path and nothing else" was correct only while
`-i` was the sole surviving run surface. [ADR-0060](0060-client-server-split-and-afkd-top.md)
restored a headless/daemon run path, and — pending the `-i` removal (a follow-on change) —
that path shipped tee-less, so a bare `afkd` daemon wrote **no** `run.log`. That is a
user-facing capability loss and it undercuts
[ADR-0063](0063-log-lines-on-the-control-wire.md), which leans on `run.log` as the
durable record the live control wire deliberately does not replace. Two corrections,
neither changing §3's on-disk contract:

- **The tee is minted on the run path, interactive OR headless.** The run-vs-hermetic
  signal is `running` (`reporter.is_some()` in `crates/app/src/lib.rs`), not the
  observation surface, so every supervised run writes its `run.log` and the feature no
  longer depends on `-i`. Only the hermetic `validate`/`doctor` build (no reporter) stays
  tee-less and filesystem-free. On the headless path the tee's `primary` is the post-tap
  console/JSON base sink (the ADR-0063 broadcast tap sees the raw `[name]` line first,
  then the base renders, then the tee's own `StampingSink` writes the stamped file copy).
- **The empty-`[service]`-label claim above holds under `-i` and `--log-format=json`
  only.** The plain headless **console** surface keeps the aligned `[name]` label (it is
  dropped only on the TUI and JSON surfaces), so its `run.log` bakes that label ahead of
  each stamped line. Accepted for the same reason: the path already names the service and
  a `run.log` holds exactly one service's lines, so the label is informational, not
  disambiguating — not worth a new unlabelled-line seam upstream of the sink.

---

## 5. Naming grammar

Segments in `[]` are optional:

```
<yymmdd>-<hhmmss>[-<ms>][-<kind>-<id>][-<attempt|m>]
```

- **`ms` is part of the timestamp:** it always sits immediately after `hhmmss`, i.e.
  **before** `kind`. It appears only under the conflict rule below.
- **`kind`** ∈ `{issue, pr, mr, card}`; **`id`** is the issue/pr/mr number or ~~the
  trello card id~~ the trello card's **short link** (amended below).
- **`attempt`** is a 1-based retry counter within one claim (unit-driven runs only).
- **Manual `t`** runs put `m` in the attempt slot; **interval** (keyless) runs have no
  kind/id/attempt at all.
- Every dir holds a `run.log` (§3, as amended).

**Conflict rule (uniform, all kinds).** Build the natural name (no `ms`). If that dir
already exists, insert `-<ms>` right after `hhmmss`. Same rule for every run type —
unit-driven, interval, and manual alike.

**Amendment (2026-07-10) — a trello `id` segment is the card's short link.** The struck
text above named a `kind = card` run from the card's internal 24-hex `id`, which appears
nowhere a human ever sees. The segment is now the card's `shortLink`: the id in its
`trello.com/c/<shortLink>` URL, which pastes straight back into a browser and reaches the
card the run came from. A card that supplies no short link falls back to its `id`, so the
segment is never empty.

This is a **naming** change only. `TRELLO_CARD_ID` — the handle the Trello API and the
bundled card-board skill key on — keeps carrying the canonical `id`. The trello example
rows below already read the amended form; a code fence cannot carry a strikethrough.

### Examples (each dir also holds a `run.log`)

Unit-driven — normal:

```
github issue #42, attempt 1     260708-090000-issue-42-1
github issue #42, attempt 2     260708-104500-issue-42-2
github pr-review #7             260708-093000-pr-7-1
gitea  issue #3                 260708-094000-issue-3-1
gitea  pr-review #9             260708-095000-pr-9-1
gitlab issue #11               260708-100000-issue-11-1
gitlab mr-review #15           260708-101000-mr-15-1
trello card AbCd1234           260708-065212-card-AbCd1234-1
```

Unit-driven — same-second conflict (`ms` inserted before `kind`):

```
github issue #42               260708-090000-338-issue-42-1
gitea  pr-review #9            260708-095000-742-pr-9-1
gitlab mr-review #15          260708-101000-119-mr-15-1
trello card AbCd1234         260708-065212-503-card-AbCd1234-1
```

Interval (keyless) — normal / conflict:

```
normal                         260708-143000
2nd run same second            260708-143000-521
```

Manual `t` (keyless, `m` in the attempt slot) — normal / conflict:

```
normal                         260708-150233-m
2nd run same second            260708-150233-882-m        (ms BEFORE the -m)
```

### The complete run-naming seam map

afkd names runs at **two distinct families of seams**, each currently producing a
*different* token shape. The grammar **replaces both**, so the implementer must touch
**both** — rewriting only the forge triggers would silently leave interval/watch/manual
runs on the old naming, dropping the grammar's keyless and manual example rows.

- **The `PerRunSubdir` arm — `crates/system/src/service.rs:285`.** This mints the
  **keyless** runs: interval/daily/hourly/watch/monthly **and** manual `t` (every
  trigger whose factory sets `prepares_scratch: false`, `crates/app/src/factories.rs`).
  Today the leaf is `format!("{prefix}-{n}")` where `prefix = sanitize(service_name)`
  (`service.rs:179`) — i.e. **`<service>-<n>`**, *not* `sanitize(unit_key)-<n>`. The
  module doc (`service.rs:9`) and tests confirm this arm *is* the interval/daily/hourly/
  watch/monthly path. This arm produces the grammar's keyless `<yymmdd>-<hhmmss>` case
  and, with the manual signal (§6a), the `…-m` case.

- **The per-vendor kind-bearing trigger leaves.** github/gitea/gitlab
  `trigger_issue.rs` / `trigger_pr.rs` / `trigger_mr.rs` and `trello/src/trigger.rs`
  each build their own leaf `self.scratch_root.join(format!("{}-{n}", sanitize(&key)))`
  (`github/src/trigger_issue.rs:274`, `github/src/trigger_pr.rs:253`,
  `gitea/src/trigger_issue.rs:294`, `gitea/src/trigger_pr.rs:273`,
  `gitlab/src/trigger_issue.rs:280`, `gitlab/src/trigger_mr.rs:267`,
  `trello/src/trigger.rs:361`/`:383`). These factories set `prepares_scratch: true`
  (`factories.rs:463`–`593`), so `service.rs` uses their prepared dir verbatim
  (`ScratchPolicy::CallerPrepared`, `service.rs:313`) — the naming happens **in the
  trigger**, not in `service.rs`. This family produces the grammar's kind-bearing cases
  (`-issue-42-1`, `-pr-7-1`, `-mr-15-1`, `-card-AbCd1234-1`).

The `run.log` creation (§4) rides these same dir-mint seams: wherever a leaf is
built, the tee's file writer is opened inside it.

---

## 6. Fork resolutions

Two forks were flagged, and the manual-vs-scheduled signal was deferred to this ADR.
All three are settled here.

### 6a. Fork 1 — `kind` not in `unit_key` today

`unit_key` (`crates/github/src/common.rs:63`, and the sibling gitea/gitlab/trello
keys) is `repo#number`, carrying no kind. It is the in-flight **claim-dedup identity**;
widening it risks changing which claims collide.

**Decision: add `kind` at the naming/dir-derivation seam only, never into `unit_key`.**
Kind is a **constant per trigger** — the issue trigger only ever emits `issue`,
pr-review only `pr`, mr-review only `mr`, trello only `card` — so it is a known label
supplied at the run-name builder beside the sanitized key and the attempt counter,
replacing today's `format!("{}-{n}", sanitize(&key))` leaves. The claim key is
untouched; kind is a pure naming-layer concern.

*Rejected:* threading kind into `unit_key` itself — it is the claim-dedup identity, and
widening it changes in-flight-claim semantics for a pure naming benefit. Kind is a
per-trigger constant, so the naming seam is the right, contained place.

**Manual-vs-scheduled signal (the `m` slot).** The keyless runs (interval/daily/hourly/
watch/monthly) **and** manual `t` runs are both minted by the *same* `PerRunSubdir` arm
(`service.rs:285`), whose only inputs today are a `prefix` + a monotonic counter — so
the naming layer cannot currently tell a manual fire from a scheduled one. The manual
signal must therefore enter from the place that already knows the kind is manual: the
**`manual_trigger_factory`** (`crates/app/src/factories.rs:391`; it sets
`prepares_scratch: false`, so it routes through `PerRunSubdir`).

**Decision:** `ScratchPolicy::PerRunSubdir` gains a run-classification input (a
`manual: bool` / kind marker, set once at wiring by the `MANUAL_KIND` factory) so the
naming layer emits `m` in the attempt slot for manual fires and nothing there for the
other keyless triggers. Pure naming-layer signal; the claim/dedup path is untouched.

*Rejected:* inferring manual at `service.rs` — the `PerRunSubdir` arm cannot distinguish
manual from interval, so the signal must come from the factory that knows the kind.

### 6b. Fork 2 — collision if two services share a work dir

Resolve **structurally, by keeping a per-service namespace segment in the path**:

```
<root>/.afkd/runs/<service-name>/<run-name>/          (the scratch dir)
<root>/.afkd/runs/<service-name>/<run-name>/run.log  (the run's transcript)
```

This mirrors today's `<tmp>/afkd/<service>/` per-service isolation exactly — only the
anchor moved from `temp_dir()` to `<root>/.afkd/runs/`. Two services sharing a `root`
therefore can never collide even on an identical `<run-name>`; within one service the
ms-conflict rule (§5) already guarantees uniqueness. The example rows (bare
`260708-090000-issue-42-1`) are the **leaf** `<run-name>`; the `runs/<service>/` parent
is the guard.

*Rejected:* relying on the ms-conflict rule alone to disambiguate cross-service
collisions (no service segment). Two services watching the same repo/issue in one `root`
would then produce runs distinguishable only by `ms`, losing the "which service" trace.
The per-service segment is free (it mirrors today's `<tmp>/afkd/<service>/`) and
structural.

---

## 7. Out of scope / risks

- **Retention & cleanup are deferred**, not designed here.
- **The tmpfs reboot-reaper is removed by this change.** Moving scratch from
  `temp_dir()` (reaped on reboot) to a persistent `<root>/.afkd/runs/` means scratch
  now **grows unbounded** on a long-lived host until a reaper is built. This is a known
  gap recorded as a decision, not an oversight — today the *only* automatic filesystem
  cleanup afkd does is git worktree teardown (`crates/engine/src/interp.rs:747`), and a
  runs-retention reaper is left to a follow-up change.

**Amendment (2026-09-28) — opting out reaches every trigger kind; a full runs disk stops
claims.** One service's run dirs can fill the host's root filesystem, after which every
other service keeps claiming units and burns their attempts in seconds on a disk that
cannot hold a brief. Retention itself stays where this section left it: by age, outside
afkd (a pruning service). Two things change.

- **`persist_runs false` now covers plugin triggers**, the same way it covers keyless ones
  (§2 amendment). A plugin trigger mints each attempt's live scratch under
  `temp_dir()/afkd/runs/<service>/<run-name>/` and, right after `classify`, deletes a clean
  attempt's dir and moves a parked or failed one onto the persistent base. Both paths go
  through one function, `afkd_system::fs::dispose_run_dir`, so they cannot drift. This
  supersedes the §2 amendment's "The vendor `CallerPrepared` triggers are untouched". The
  move now recreates symlinks as symlinks rather than following them: a directory link or
  a dangling link (a venv's `lib64`, a `node_modules/.bin` entry) used to fail the copy and
  strand the run in temp.
- **A nearly full runs disk stops claims.** A plugin trigger measures the free space under
  its runs tree before each claim and claims nothing below 2 GiB, logging the drop once and
  the recovery once. A host fault no longer spends a unit's attempts or files it as a
  problem. Keyless triggers are not gated, since a pruning service is what has to keep
  running on a full disk.

---

## 8. Consequences

- **Runs become inspectable.** A completed or failed run leaves both its workspace and
  a full transcript on disk under `<root>/.afkd/runs/<service>/<run-name>/`, the latter
  as that dir's `run.log`, keyed by a self-describing name (date, time, kind+id,
  attempt).
- **Small and centred on existing seams.** The anchor move (`scratch_root`), a
  per-run file tee off the existing `LogSink`/`StampingSink` boundary, and the run-name
  grammar — no new logging machinery, no new namespace convention (`.afkd/runs/` is a
  peer of `.afkd/worktrees/`), and `unit_key` untouched.
- **Both naming seams must move together.** The grammar replaces *two* token shapes —
  `<service>-<n>` at `PerRunSubdir` and `sanitize(unit_key)-<n>` at the vendor leaves —
  so the implementation touches both families or silently strands the keyless/manual
  runs on the old naming (§5).
- **Persistence has a cost.** Unbounded growth until a retention reaper lands (§7),
  accepted as a deferred follow-up.
