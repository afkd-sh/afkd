# ADR-0068 — The run-trace seam and the collapsible run tree in `afkd top`

Status: accepted; **implemented**, 2026-07-14. A **run trace** — the nested shape of a
single fire, `workflow ▸ agent ▸ tool-call`, with per-node cost, duration, output
size, and outcome — surfaced in `afkd top` as a **collapsible tree** beside the flat
log pane. This is a **design-only** record (like
[ADR-0063](0063-log-lines-on-the-control-wire.md) and
[ADR-0066](0066-service-groups-and-tree-view.md)): it fixes the shape every sibling
change in this family builds against, so a change can land the engine seam, the wire
frame, or the row kind without re-deciding it. No code, config, or test ships with
this ADR. **This was a design-only record at authoring** — the ADR came first, the
implementation later (the run trace and its `o` collapsible tree ship, and `afkd
trace` reads one back offline), so the "design-only" framing above describes the
record, not the feature.

The target — a 12-minute, `$3.23` run rendered as ~65 rows that fit one
screen, where today the same run is 2469 flat log lines and the single `✗` is
buried in ~800 rows of output:

```
                                                                          OUT    TOOK  ST
⊟ ⬢ webshop_sandbox                                                            12m23s  ✓
└─ ⊟ wf webshop_task                                                    $3.23  12m22s  ✓
   ├─ ⊟ wf webshop_prep                                                          10ms  ✓
   │  ├─ ⚙ rm -f $AFKD_SCRATCH_DIR/plan.md                               0 ln     3ms  ✓
   │  └─ ⚙ rm -f $AFKD_SCRATCH_DIR/*-feedback.md                         0 ln     2ms  ✓
   ├─ ⊟ wf webshop_plan                                                 $1.16   3m12s  ✓
   │  ├─ ⊟ 🤖 webshop_builder · 20-plan-build.md      13 turns · 265k  $0.65   2m04s  ✓
   │  │  ├─ ⚙ cat docs/agents/00-conventions.md                       88 ln    0.0s  ✓
   │  │  └─ ✎ plan.md                                                145 ln    0.0s  ✓
   │  ├─ ⊘ if plan.blocked → false                                                    ⊘
   │  └─ ⊟ 🤖 webshop_critic · 21-plan-critique.md    11 turns · 155k  $0.51   1m08s  ✓
   └─ ⊟ wf webshop_commit                                              $0.73   4m04s  ✓
      └─ ⊟ 🤖 webshop_builder · 40-commit.md          18 turns · 546k  $0.73   4m04s  ✓
         ├─ ⚙ cargo update --workspace                               16 ln    0.1s  ✓
         ├─ ⚙ tools/bcx                                              84 ln   47.2s  ✗
         │    ▏ webhook::tests::probe_binds — ConnectionRefused (os 111)
         ├─ ⚙ tools/bcx                                              91 ln   61.0s  ✓
         └─ ⚙ git push                                                2 ln    2.4s  ✓
```

Scope: two files — this record, and a row in
[the index](README.md). No code, config, or test ships. Every shape below (the
`TraceSink` seam, the `TraceNode`/`TraceEvent` types, the `Frame::Trace` wire
variant, the fourth `ViewMode`, the reconciliation rules) is stated as the
**decided design**; each sibling change lands one slice against it. This record's
number is `0068`, not `0067`: `0067` is reserved for the record on reusable agent
sessions and the `@{run:thread}` fact. The gap is deliberate and
correct even if that record never lands.

---

## Context

A fire already **has** a shape — `workflow ▸ agent ▸ tool-call`, nested five deep
— and every fact an operator would want in that tree already exists at some point
in the process and is then `format!`'d into a string and discarded. The
dashboard's log pane ([ADR-0027](0027-log-capture-seam.md) /
[ADR-0035](0035-stream-child-output-to-service-log.md)) is the only view of a
run, and it is a flat, monochrome wall: a 12-minute run emits ~2469 lines, of
which ~130 are events and the rest are output bodies. Seven distinct sites throw
away the structure:

1. **The `Reporter` seam is per-service flat.** `crates/engine/src/report.rs:31`
   — the trait's 12 methods each carry `service: &str` as their **only** identity
   (`step_entered` at `report.rs:53`). No step id, no parent, no depth, no
   correlation id: the seam cannot express a tree.

2. **`run_cmd` emits no events at all.** Its exit code and duration *are* measured
   (`crates/system/src/command.rs:151` starts the `Instant`, the coded exit is
   built at `:159`) and then baked into a narration string and thrown away — no
   `Reporter` call carries them out.

3. **There are no exit events.** `step_entered`
   (`crates/engine/src/report.rs:53`) fires at exactly four sites — `RunAgent`
   (`crates/engine/src/interp.rs:460`), `RunWorkflow` (`interp.rs:638`),
   `InWorktree` (`interp.rs:972`), `InSandbox` (`interp.rs:1001`) — and is
   **enter-only**. Nothing marks a step *closing*, its status, or its duration.

4. **`agent_finished` is nearly blind.** `interp.rs:570` reports
   `(turns, tokens, cost)` — no agent name, no duration (measured then dropped),
   no outcome. A **failed** agent emits nothing, so a red agent node is currently
   impossible.

5. **Per-node cost already exists and is summed away.** The `Flow` accumulator in
   the interpreter holds `{signal, cost, turns, tokens}` at *every* container and
   is collapsed into one scalar as it unwinds (`run_seq`, `RunWorkflow` at
   `interp.rs:638`, `Repeat`, `InParallel`), so the per-node breakdown is lost.

6. **Tool calls exist only as text.** `crates/claude/src/stream.rs:116` does
   `format!("tool: {name}(…)")` and drops the `Value` — discarding the tool-use
   id, the result body's byte length, the `is_error` flag, and the
   `parent_tool_use_id` that gives nested tools their shape. And `WorkerTask`
   (`crates/engine/src/worker.rs:34`) carries a `log_capture` (`:83`) but **no**
   report handle — the provider physically cannot emit a structured event today.

7. **Nothing counts output.** `pump_to_sink`
   (`crates/system/src/prefix.rs:158`) reads a child's stream line by line and
   returns `()`; the line count that would fill the `OUT` column is never tallied.

The design below adds a seam that carries the tree, a wire frame that ships it
lossily, and a client-side view that renders it — additively, touching no
existing narration or headless byte stream.

## Decision — 1. A new engine seam: `TraceSink`

The seam is a **new `TraceSink` trait**, a third sibling of `LogSink` and
`Reporter`, living in `crates/engine/src/trace.rs` — **not** new methods on
`Reporter`.

It takes the same ownership shape documented for `LogSink` at
`crates/engine/src/log.rs:18-24`: the trait is defined in the backend leaf
(`engine`), the real impl lives in the frontend, the default is a no-op, and the
seam itself is OS-free and vendor-blind. A handle rides `RunContext` alongside
`report`/`log`, stamped the same way (decision 3).

**Reason — the prune class.** `Reporter` carries low-volume *service state* whose
loss desyncs the client's fold and is therefore fatal (see decision 4);
`TraceSink` carries high-volume *trace nodes* that are loss-tolerant. Putting
trace methods on `Reporter` would force lossy events down the lossless prune
path, and the two cannot share a channel discipline. A separate seam keeps each
event on the prune class it needs.

## Decision — 2. The node model — vendor-blind

Per [ADR-0006](0006-provider-architecture.md) §3/§5 the engine and the wire may
not name Claude. The decided types are vendor-blind:

```rust
pub struct TraceNode { id: u64, parent: Option<u64>, kind: NodeKind, label: String, detail: String }
pub enum NodeKind { Workflow, Agent, Cmd, Tool, Sandbox, Worktree, Guard, Parallel, Repeat, Sleep, Fs, Lifecycle }
pub enum NodeStatus { Ok, Failed, Skipped, Killed, Running }
pub enum TraceEvent {
    Opened { node: TraceNode, at: StampTime },
    Closed { id: u64, status: NodeStatus, elapsed_ms: u64,
             out: Option<OutSize>, cost: Option<f64>, turns: Option<u32>, tokens: Option<u64> },
}
pub enum OutSize { Lines(u64), Bytes(u64), Diff { added: u64, removed: u64 } }
```

All Claude-specific projection — which tool `input` key to show in a `Tool`
node's label, how `parent_tool_use_id` nests one tool under another — stays
inside `crates/claude`. The engine and wire see only `NodeKind`/`NodeStatus`.

**Which `Step` variants get a node** (decided, so no sibling re-litigates it):
`RunWorkflow`, `RunAgent`, `RunCmd`, `InSandbox`, `InWorktree`, `If` (a `Guard`
node, `Skipped` when the guard is false), `Repeat`, `InParallel`, `Sleep`, the fs
verbs, `Fail`, and `AfkdLifecycle`. **Not `InEnv`** — it narrates nothing today
(deliberately: env bindings carry secrets), so it emits no node. And
**`foreach`/`map` can never be nodes**: the loop pass in `crates/config/src/loops.rs`
erases them before the engine sees them, so the interpreter's loop arm is literally
`unreachable!("foreach is expanded by the loop pass before lowering")`
(`crates/engine/src/interp.rs:1151`). This is recorded so no sibling change tries to
emit one.

> **Amendment (2026-07-21, `feat(tui): show a running times loop's current iteration in the
> run tree`).** `TraceEvent` gains a **third** variant, `Relabeled { id, label }` — a fact
> that changes *while* a node is open, which fits neither the open (decision 7's "the tree
> shape is fixed at open") nor the close ("the outcome only at close"). A `times N` loop node
> was minted `times 3` at open and read that for its whole life, so an operator watching a
> loop sit for 52 minutes could not tell which pass it was on. The interpreter now emits one
> relabel at the **start** of each pass (`times 2/3`), so the number shown is the pass
> currently executing — and, because the last relabel emitted is also the last one before the
> close, a `break`-shortened loop settles on the pass it actually reached rather than claiming
> the full `N`. Four consequences worth pinning:
>
> - **Generic, not repeat-specific.** The event carries the composed `label`, not a
>   `{done, total}` counter, so the engine keeps owning every node's display text
>   (`trace_descriptor`), the renderer needs no change beyond one `unwrap_or`, and the next
>   "a fact changed mid-flight" case needs no further wire growth.
> - **No `PROTO_VERSION` bump.** The wire `op` is additive: an older client decodes it to
>   `TraceEvent::Unknown` and ignores it (§3 skew rule), leaving the as-opened label — a stale
>   count, not a broken fold. Likewise a `trace.jsonl` reader that predates it drops the line.
> - **Loss-tolerant, like the rest of the seam** (decision 4): a dropped relabel is corrected
>   by the next pass's, and a relabel for an id the fold never opened is ignored (rule 1's
>   posture).
> - **The client folds it as an *overlay*, never a mutation.** `Node.label` stays the
>   as-opened fact and `Node.relabel: Option<String>` carries the live text, because
>   `TraceTree::open`'s replay-dedup compares `label` to tell an identical backfill/live
>   replay from a daemon restart — and wipes the tree on a mismatch. A relabel that overwrote
>   `label` would make a busy service's backfilled-then-replayed loop node compare
>   `times 2/3 != times 3` and nuke the run tree mid-fire.

## Decision — 3. Node identity — a per-service monotonic `u64`

Each node's `id` is a **per-service monotonic `u64`**, drawn from an
`Arc<AtomicU64>` stored on `RunContext` (`crates/engine/src/context.rs:68`,
beside the existing `log: Arc<dyn LogSink>` at `:141`). It is stamped by
`ReportingRunner::stamp` (`crates/engine/src/supervisor.rs:182`), the same seam
that stamps `report`/`log`/`control`/`service` onto the cloned base ctx via the
`with_*` builders (`:184`) — and, matching the existing stamp-point discipline,
**also copied in `context_for`**, which rebuilds the ctx for the interval-family
triggers.

**It must be atomic.** `in_parallel` runs its branches on scoped threads that
share one *cloned* `RunContext`, so the id source is genuinely concurrent; a
plain counter would race. Because siblings under `in_parallel` allocate ids in
whatever order the threads reach the counter, **sibling order under `in_parallel`
is nondeterministic** — the tree renders children in *open* order and this record
says so (see Consequences), rather than pretend a stable order the engine does
not have.

## Decision — 4. The wire — `Frame::Trace(TraceEvent)` in the **lossy** prune class

A new variant `Frame::Trace(TraceEvent)` joins `Event`/`Command`/`Meta`/`Log` on
the `Frame` enum (`crates/app/src/proto.rs:125`, variants at `:127`–`:137`). This
is the sharpest decision, and it turns on the two contrasting broadcast
disciplines already in the host:

- **`BroadcastReporter::emit`** (`crates/app/src/host.rs:596`) ends with
  `clients.retain(|c| c.tx.try_send(line).is_ok())` (`:635`) — a full
  `CLIENT_QUEUE = 1024` (`host.rs:270`) queue **drops the client**, because a lost
  `Reporter` event would desync the client's service-state fold beyond repair.
- **`BroadcastLogSink::broadcast`** (`host.rs:870`) does `let _ = try_send`
  (`:884`) — **drops the frame, keeps the client**, because logs are lossy by the
  [ADR-0027](0027-log-capture-seam.md) contract.

**Trace frames take the log rule** — drop the frame, keep the client. Trace is
high-volume and a dropped node is recoverable; dropping the *client* to preserve
every node would be the wrong trade. That choice imposes a requirement on the
client fold: **it must tolerate a lost `Opened` or `Closed`.** The reconciliation
rules, decided here:

- a `Closed` for an **unknown id** → ignore it;
- an `Opened` whose **`parent` is unknown** → attach the node to the root as an
  orphan;
- **closing a node implicitly closes any still-open descendant** as
  `NodeStatus::Unknown`;
- a node still open when its **service goes idle** → its `Running` status decays
  to `Unknown` on the next `FireStarted`.

**No `PROTO_VERSION` bump.** `Frame` already carries a `#[serde(other)] Unknown`
catch-all (`proto.rs:139`) and `deny_unknown_fields` is never set, so an older
peer decodes a `trace` frame to `Unknown` and drops it — exactly the additive
case [ADR-0060](0060-client-server-split-and-afkd-top.md) §3 reserves the no-bump
rule for, and the precedent [ADR-0066](0066-service-groups-and-tree-view.md) set
by adding `ServiceState.group` with no bump.

## Decision — 5. Attach semantics — live-only

A fresh `afkd top` gets an **empty tree** and fills forward as `Trace` frames
arrive. The daemon keeps **no** trace ring — exactly the discipline
[ADR-0063](0063-log-lines-on-the-control-wire.md) §2 set for log lines on the
control wire.

**Reason.** A daemon-side ring is new unbounded state, and backfilling it into a
fresh client's first frame is a multi-hundred-KB snapshot line on the wire. Both
costs are avoided by never storing the trace daemon-side. **Honest cost, recorded:
attach mid-run and you see only what happens next** — the portion of the current
fire before you attached is gone, the same way the log pane's scrollback starts
at your attach point.

> **Amendment (2026-07-15, `feat(cli): render a past run's tree from its persisted
> trace.jsonl`).** The live-only decision now has an **on-disk read-back
> counterpart**: `afkd trace <service>/<run>` (or a path) renders a **completed**
> run's tree **offline**, from the `trace.jsonl` every fire already persists beside
> its `run.log` (decision 9 / [ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md) §3) — no daemon,
> no socket. This does **not** reintroduce either cost decision 5 rejected: the file
> is read **on demand, off the hot path**, so there is still no daemon-side ring and
> no snapshot on the wire. The honest cost above stands for the *live* view; the
> durable record is how you recover "the tree of *that* run" after the fact. The
> reader is the **inverse of the wire fold** — a `trace.jsonl` line → engine
> `TraceEvent` → the same `TraceTree` fold (its four reconciliation rules give a
> truncated/killed file graceful degradation) → the same ratatui-free `treeview`
> render (`render_offline`). The deserializer lives in `crates/app` (which owns the
> wire↔engine trace map and depends on `serde_json`), **not** in the serializer-free
> engine ([ADR-0006](0006-provider-architecture.md) §3/§5, ADR-0059); the write
> schema (`log.rs::render_event`) is the read contract, mirrored — not a second shape.

> **Amendment (2026-07-16, `feat(top): seed run tree, activity peek, and log view from
> persisted trace.jsonl/run.log on attach`).** The offline read-back above now has a
> **live counterpart**: a **local** `afkd top` (a UDS client, sharing the daemon's
> filesystem) seeds **each not-busy service's** run tree — and, transitively, its
> activity peek — from that service's **latest persisted run** on attach, folding the
> run's `trace.jsonl` through the **same** `read_trace_events` + `TraceTree::apply` path
> the wire fold uses (`crates/app/src/backfill.rs`), **before** any live frame streams.
> So a cold `afkd top`, and a closed-and-reopened one, show the most recent run instead
> of an empty tree. This still honours decision 5 in spirit: **no daemon-side ring** — the
> durable per-run file is the only source, read **on demand** (a TCP client, having no
> filesystem path, keeps the live-only behaviour; a daemon-served backfill for it is a
> possible follow-up — **that follow-up shipped on 2026-07-22 for the tree; see the
> amendment below**). A **busy** service is skipped — its current run is owned by the
> live stream exactly as before — so the backfilled file and the live stream never
> overlap (no duplicate in-progress node). The **latest run per service** is chosen by the
> run dir's **mtime**, not its name: the run-name grammar's optional `-<ms>` conflict
> segment sits *before* the kind suffix ([ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md) §5), so a
> same-second conflict name (`…-405-m`) sorts *before* the earlier natural name (`…-m`) —
> lexical order is not chronological, and mtime also skips a same-second **abandoned** empty
> run dir in favour of the one that actually wrote. The cross-restart id hazard — a daemon
> restart resets the per-service node-id counter to 1, so a fresh live fire re-uses a
> backfilled run's low ids — is closed inside the fold itself: `TraceTree::open` is
> **reset-on-reopen**, clearing the tree and rebuilding from the fresh root when an
> `Opened` re-uses an id already held (impossible within one generation, so a no-op in
> normal operation). The live run then supersedes the stale backfilled one cleanly; the
> older run stays reachable via `afkd trace`.

> **Amendment (2026-07-16, `fix(top): backfill the recent-N run dirs per service so init-run
> nodes survive a restart`).** The **tree** read-back above is amended from the *latest*
> completed run to the **recent-N run dirs per service** (N a small compile-time bound,
> `TREE_BACKFILL_RUNS`); the **log** read-back stays **latest-run-only**. Why: a service's
> `init` lifecycle (per-service monotonic id 1) and each fire (ids 2, 3, …) persist in
> **separate** run dirs — each fire is its own `trace.jsonl`. The live tree unions init +
> every fire, but the latest-single-dir fold always lands on a *fire* (init runs at boot,
> earliest by mtime), so the init subtree — e.g. a `⊘ not is_dir …/.git`
> guard — vanished on every client restart. No single-dir fold can fix this: the guard and
> the cmd never coexist in one file. So the tree now folds each service's recent-N run dirs
> **oldest→newest** through the **same** `read_trace_events` + `TraceTree::apply` seam — no
> second reader, no parallel tree logic, and `afkd trace <service>/<run>` stays single-run.
> The union across dirs is produced entirely by the existing fold: distinct fire roots
> (ids 1, 2, 3…) coexist because none re-mints another's id within a generation. **Generation
> trim needs no disk-side bookkeeping**: folding chronologically, a newer daemon generation's
> init (id 1 again) reopens a held id, so `TraceTree::open`'s existing reset-on-reopen clears
> the prior generation's nodes and rebuilds from the fresh root. *(Superseded — both the
> recent-N bound and this generation-trim mechanism are corrected by the **2026-07-28**
> amendment below; the trim is a fold rule keyed on an id **regression at a root**, not a side
> effect of a collision.)* Run dirs are ordered by
> **mtime** (a dir with no readable `trace.jsonl` — an abandoned empty run — is skipped so it
> never takes a slot). **Honest cost, recorded:** the bound is single-digit so attach never
> reads a service's hundreds of historical traces; a service that has fired more than N times
> since boot has its init run outside the window and does *not* recover its init node — the
> accepted price of a bounded attach (the rejected alternative, scanning back until an id-1
> init is found, is exactly the unbounded attach cost this bound forbids).

> **Amendment (2026-07-20, `fix(top): backfill a busy service's log too, behind an idempotent
> ring seam`).** The 2026-07-16 amendment's "**a busy service is skipped**" no longer holds for
> either surface. The **tree** stopped skipping busy services first (its `TraceTree::open` id
> fold already makes the disk↔live overlap a no-op); the **log** now follows, so the on-attach
> backfill is uniform: every service, both surfaces. The log's overlap is made safe by the
> ring's own idempotent key, `LogSeam` — see
> [ADR-0063](0063-log-lines-on-the-control-wire.md)'s 2026-07-20 amendment for the mechanism
> and its recorded weakness. The log stays **latest-real-run-only** (the tree's multi-run union
> is a tree concern), anchored on the last entry of the very same trace-filtered
> `recent_run_dirs` list the tree folds, so the two can never disagree about which dir is real.

> **Amendment (2026-07-17, `fix(engine): nested run_workflow emits no trace`).** The two
> earlier amendments' premise — that "the `trace.jsonl` every fire already persists beside its
> `run.log`" (2026-07-15) — held **only for the keyless `PerRunSubdir` triggers**
> (interval/daily/fswatch/webhook). The **vendor `CallerPrepared` triggers** (trello, and the
> gitea/github/gitlab issue+PR/MR pair) mint their own per-attempt run dir and open `run.log`
> there directly, *bypassing* `ServiceRunner::install_trace` (which is gated to
> `PerRunSubdir`) — and they armed **only** `run.log`, never the `JsonlTraceSink`. So every
> card-board pipeline persisted **no** `trace.jsonl`
> across all its runs, even though the **live** `BroadcastTraceSink` still fanned nodes to
> attached clients (it wraps the `TraceHandle` regardless of trigger kind). This is why both
> `afkd trace` offline **and** the on-attach backfill above returned empty for exactly those
> services: the run-tree emptiness there was a **disk-arming gap**, not the live-only cost this
> decision records. The fix arms each fire's `trace.jsonl` on the same per-service
> `JsonlTraceSink` at the vendor dir-mint seam, beside `run.log`, mirroring the keyless path
> (the shared `forge::RunFileLog` guard for the six forge triggers; trello's parallel local
> copy) — so `trace.jsonl` is now armed by **both** the keyless `PerRunSubdir` path **and** the
> vendor `CallerPrepared` triggers, through arbitrary `run_workflow` nesting depth (the
> interpreter already propagated the trace context through nested `run_workflow` — only the
> disk sink was unarmed). The separate live-only cost stands for a mid-run *attach*; a
> persisted `run.log` still backfills the log view on reopen.

> **Amendment (2026-07-22, `feat(top): serve the run-tree backfill to a TCP client`).** The
> 2026-07-16 amendment's parenthetical — "a TCP client, having no filesystem path, keeps the
> live-only behaviour" — no longer holds for the **tree**. A remote `afkd top` attached to a
> service that had been firing for a while rendered `empty`, then filled with bare,
> parentless leaves: a live-only client's tree begins at the attach instant, so the tool nodes
> that arrived next had ancestors it never saw, and `TraceTree`'s orphan rule re-roots those
> children **permanently**. The daemon now performs the client's own read on its **own** disk —
> the same `tree_backfill_run_dirs` + `tree_backfill_events` seam, so the recent-N bound and the
> oldest→newest order are *shared code*, not two implementations that could drift — and bursts
> the events to the attaching TCP client as `Frame::Backfill(Trace)`, an additive wire variant
> (no `PROTO_VERSION` bump, [ADR-0060](0060-client-server-split-and-afkd-top.md) §3). The client
> folds them through the same `TraceTree`; only the last-activity stamp is skipped, because
> replayed history is not output *now* and the snapshot's `last_activity_ms` is already the
> daemon's own truth. This still honours decision 5: **no daemon-side ring** — the durable
> per-run files remain the only source, read on demand, per connection (so a reconnect reseeds
> with no second call site).
>
> **The ordering is the design.** The daemon **registers the client first and reads the disk
> second**, off the registry lock (reading under it would back-pressure the log/trace hot path
> the `BroadcastTraceSink` contract forbids). Register-first means the overlap window yields
> *duplicates*, which `TraceTree::open`'s identical-`Opened` no-op folds once — the same
> property the local path relies on; read-first would leave a window in which an event reaches
> neither path, and one missed ancestor is exactly the orphaned-leaf symptom. Wire order is then
> imposed by a **second, seed queue** on the connection's writer thread, drained to completion
> before the live queue: backfilled content precedes live content by construction. The seed is
> sent **blockingly** — unlike the live stream's lossy `try_send` (decision 4), a dropped
> backfill frame would orphan every live child beneath it. A live frame arriving during a long
> seed can still be dropped under decision 4's unchanged rule.
>
> **The local UDS path is untouched** (it reads its own disk — cheaper, off the wire), and the
> two paths are held to structural equality by a parity assertion over one shared fixture
> (`crates/app/src/parity.rs`). **Scope, recorded explicitly: the tree only.** The **log** half
> of the on-attach backfill is *not* served, so a remote client's log pane still starts empty and
> fills forward. Its overlap safety rests on `LogSeam`, a client-side content-keyed guard armed
> from the exact texts the backfill pushed; serving it needs the client to arm from received
> frames — a second frame tag plus seam plumbing plus its own parity fixture, a change of
> comparable size, left as its own change rather than bundled here.

> **Amendment (2026-07-28, `fix(top): the run-tree backfill wipes the live fire — a re-minted id
> generation collides mid-run and re-roots every node`).** The 2026-07-16 amendment got the
> generation trim wrong in both halves, and the two together decapitated the **live** run:
> attaching to a busy service showed one orphan leaf where its run tree should be.
>
> **Generation trim is a *fold* rule, keyed on an id regression at a root — not a side effect of
> an id collision.** "A newer generation's init reopens a held id" holds only while the older
> generation's *retained* range still starts at 1. It normally does not: dirs age out of the
> window from the bottom, so what survives of the older generation is its **highest** ids, and
> the first collision lands wherever the new counter re-enters that retained range — **in the
> middle of some later run**, where the reset takes the live fire's own ancestors with it and
> every event after it re-roots as an orphan (rule 2 never re-links). Worse, two generations
> whose retained ranges do not overlap collide **not at all**: no reset fires, and the older
> generation's higher ids then masquerade as the newest nodes, so the peek anchors on
> yesterday's run. Mixing generations is unsafe even when nothing collides. So `TraceTree::open`
> now resets when an `Opened` **declares no parent** and its id is `≤ newest()` — the real
> signature of a re-minted allocator (`TraceHandle::new`, on every daemon boot *and* every cold
> reload). Scoped to declared roots deliberately: a re-mint always begins with a fresh fire root,
> while an orphan or an `in_parallel` emit race inside a run must never wipe a tree. Order inside
> `open` is load-bearing — identical-replay dedup first (the backfill↔live overlap stays a
> no-op), then the generation guard, then the existing different-shape reset.
>
> **The window is bounded by the tree's own node capacity, not by a dir count.**
> `TREE_BACKFILL_RUNS` is deleted; `tree_backfill_window` walks a service's trace-bearing run
> dirs newest→oldest, keeping whole runs until the kept nodes reach `TRACE_TREE_CAPACITY` — the
> same bound `evict_to_capacity` enforces on a connected client, mirroring how the log half
> already tails to `LOG_RING_CAPACITY` rather than to a second constant. A dir count has no
> counterpart in a connected client: a service that had fired 20 times since its last reload
> would show 20 runs under `o` to a client that stayed and 8 to one that reconnected. The walk also
> **stops at the first id regression** across dirs — but that stop is an *optimisation*, not the
> correctness boundary (the fold rule above is); its job is to not read, ship and fold events the
> fold would immediately wipe, so being conservative there is free.
>
> **The contract, stated once:** attaching — TCP or UDS, at any instant — yields the tree a
> client connected since the generation began is holding, in both the inline peek and the `o`
> run tree. A parity assertion (`crates/app/src/parity.rs`) checks exactly that over one
> fixture spanning a re-mint, folded live and read back from disk.
>
> **Honest cost, rewritten** (superseding the 2026-07-16 "does not recover its init node"): runs
> from **before the last re-mint** are outside the window by design — a client that stayed
> connected does not hold them either, since its own live stream is wiped at the re-mint and a
> daemon restart drops its socket into this very backfill — and `afkd trace <service>/<run>`
> still reads any of them back. The attach burst is correspondingly fatter (node-bounded, not
> dir-bounded), mitigated by reading each candidate trace exactly once and by the generation stop
> firing long before the capacity one in practice. One deliberate exception to the contract: a
> **fire-less** lifecycle dir (a reload's lone `sandbox`/`worktree` wrapper) takes no slot and
> does not vote on the boundary, so right after a reload the window is still the previous
> generation's fires — the last real work stays on screen instead of the peek going blank until
> the first fire.

> **Amendment (2026-10-20, `fix(app,engine): afkd runs lists a run ok while it is still
> running`).** A run's `trace.jsonl` now records the run's own beginning and end, apart from its
> nodes: `{"ev":"began","root":"…"}` and `{"ev":"ended","outcome":"ok","elapsed_ms":N}`, `outcome` being
> `ok` or `failed`. Nodes alone cannot say when a run is over. A sandboxed body opens one root
> for the whole run, but an unsandboxed one opens a root per top-level step, so between two
> steps every root on disk is closed and `afkd runs` read the first step's close as the run's
> verdict.
>
> `ServiceRunner` writes both records around the interpreter, whatever the body's outcome
> (success, a failed step, `fail(…)`, a cancel or a drain), straight onto the per-run
> `JsonlTraceSink` (`run_began`, `run_ended`). The outcome maps as the live `run_ok`/`run_failed`
> edge does (`Proceed`/`Break` ok, `Fault` failed), and the time is the body's wall time. They
> are **not** `TraceEvent`s, so they never reach the wire, the live stream, the tree or
> `afkd trace`. Every node reader drops them as an unknown `ev`, as the additive rule above
> already requires of a peer that predates them. The beginning rides the lazy open, written as
> the line before the first node, so a run that opens no node still leaves no file. The end is
> written only to an open file.
>
> The verdict (`afkd runs` and the attach-time run counters, one path) and TOOK come from the
> end record alone. A trace with no end record is an unfinished, uncounted run, however its
> roots closed: there is no fallback to them (ADR-0069). A daemon killed mid-run writes no end,
> so its run stays unfinished.

> **Amendment (2026-11-21, `feat(lang,engine,wire): trace steps as written, with failures`).**
> The trace names each step the way the config writes it, so a narration can be drawn from
> trace events alone. Four facts change:
>
> - **The beginning names the run's root.** `{"ev":"began","root":"…"}` carries the line the
>   run's tree reads as: the body code's `name` (a script's `main`, a lifecycle body's slot
>   key), with `(<claim>)` when the run has a claim (`on_run(ENG-2011)`). `root` is required.
>   `Body::root` builds it and `ServiceRunner` passes it to `run_began`, which keeps it until
>   the lazy open, so it is still the line before the first node.
> - **A new node kind, `call`** (`NodeKind::Call`), for a git call and a plugin action or
>   withable scope: `git.fetch("origin", "master")`, `kanban.move_to(…)`. A git call's `cmd`
>   node runs beneath it. Labels everywhere are the written call with its arguments as afk
>   literals (`Val::written`), maps and records elided as `{…}` and secrets masked.
> - **Two records join `TraceEvent`: `Said { parent, text }` and `Failed { id, error }`.** They
>   are written to `trace.jsonl` (`said`, `failed`) and read back, but **never put on the
>   wire**: `trace_event_to_wire` gives `None` for them, so no live stream, backfill or client
>   tree carries them, and the TUI tree ignores them. `Said` is an agent's text, parented like a
>   tool node (its `Task`, else the agent). `Failed` is why a step failed, with `id` `null`
>   for a fault raised before any node opened, the run's own.
> - **A fault is a `Failed` event, not a `Lifecycle` node.** `record_fault` no longer opens a
>   `Lifecycle` node to carry the text: it narrates `[fail]` and emits `Failed` on the current
>   node. A failure is emitted once, where it arises (the node's own close, or `fail(…)`
>   marking its fault `traced`), and the scopes do not pass a body's failure up.
>
> Both new events go through `MaskedTrace`, which masks the `Said` text and the `Failed` error
> as it does a label. The wire gains only the `call` kind.

## Decision — 6. The client-side tree, bounded

The tree lives **client-side, per service**, beside `CardModel.log: LogRing`
(`crates/tui/src/model.rs:308`). Like the log ring it is **bounded** — the log
ring is `LOG_RING_CAPACITY = 2000` (`crates/tui/src/logring.rs:18`); the trace
tree gets an analogous cap.

**Eviction unit: whole completed root nodes, oldest first** — evict a *run* at a
time. A partially-evicted run would render a tree with dangling children and a
missing root, so a run is either wholly present or wholly gone. The currently
in-flight run's root is never evicted while it is still open.

## Decision — 7. The view — a fourth `ViewMode`

Today `ViewMode` is `List | Log | Info` (`crates/tui/src/model.rs:633`). The tree
is a **fourth mode**. The concrete choices:

> **Amendment (2026-07-14, the view slice `feat(tui): a collapsible run-tree view
> in afkd top`).** The open key is **`e`** (not `v`) and expand-all / collapse-all
> are **`E`/`A`** (not `L`/`H`), settling the open key decision.
> All are verified free in `translate_list_key`/`translate_log_key`;
> the choice is cosmetic (mnemonics), and the seam/glyph/cursor/collapse-set
> decisions below stand unchanged.
>
> **Amendment (2026-07-15, `feat(tui): make the run tree the default run view`).**
> The tree and the log are **no longer co-equal peers**. The **tree is the default
> run view**: drilling into a service from the list (`o`) lands in the tree, and the
> flat **log is a drill-down** from it, reached by the tree's `o` (`TreeOpenLogAtNode`
> — a node's own output, or the whole-service log when the tree is empty, so a thin
> trace is never a dead-end). `o`/`Esc` in the log pops back to the tree it came from
> (a client-side `UiState.log_from_tree` records provenance; the cursor is preserved).
> The old peer open key **`e` is retired** (list `o` now opens the tree). Each footer
> advertises the cross-view route — the tree footer names `[o] log`, the log footer
> `[o/esc] tree`. This is a navigation/default flip only: the seam, glyphs, cursor,
> collapse-set, and both surfaces' render guarantees below stand unchanged.

- **Enter the view from the list with `e`** (**e**vents; amended — see the note
  below). `e` — a free, unshifted lowercase letter, like the sibling per-service
  views `o` (log) and `i` (info) — opens the run tree, and reads as "events"
  (the trace stream). **`i` is not rebound**: `shell.rs:1438` records the old
  `i`-scroll as the headline bug, and rebinding it would reopen it. Inside the
  tree `e` is inert; **`Esc` is the only way back** to the list.
- **Single-node keys reuse `Enter`, `Space`, `h`/`←`, `l`/`→`** for
  toggle/collapse/expand of the selected node. All four are free in
  `translate_log_key` (`shell.rs:1441`) and already carry exactly this meaning in
  `translate_list_key` for group rows ([ADR-0066](0066-service-groups-and-tree-view.md)),
  so reusing them inside the new view is symmetric with no rebinds.
- **Expand-all `E`, collapse-all `A`** (amended — see the note below). Capital
  means "the whole tree," and `E`/`A` read as e**x**pand / **a**ll-collapse;
  both are unbound everywhere, so no collision.
- **Glyphs.** `⊞`/`⊟` for collapsed/expanded, the same squared plus/minus the
  service tree uses (currently inline literals at `crates/tui/src/layout.rs:277`)
  — lift them to shared `pub(crate)` consts so both trees read from one place.
  Reuse the existing `pub(crate)` `TREE_CONNECTOR_MID` (`layout.rs:60`) and
  `TREE_CONNECTOR_LAST` (`layout.rs:64`). ADR-0066's rationale for *not* using
  ▸/▾ (they collide with the busy `▶` glyph) applies here too.
- **A cursor.** The log view has **none** — `LogScroll` is
  `Following | Frozen { top }` (`model.rs:686`), pure scroll with no selection.
  Collapsing a node needs a *selected* node, so the tree view adds a new
  `UiState` cursor field, distinct from `ui.selected` (`model.rs:818`), which
  belongs to the list.
- **A second collapse set.** `UiState.collapsed: BTreeSet<String>`
  (`model.rs:858`) is keyed by *group name* (ADR-0066). The tree needs its **own**
  collapse set, keyed by **node id** — a separate field, not an overload of the
  group set.

> **Amendment (2026-07-15, `feat(tui): collapse agent nodes by default in the run
> tree`).** The run tree opens **shallow**, not fully expanded: **agent nodes
> (`NodeKind::Agent`) default to collapsed** — their tool-call subtrees are opt-in
> detail — while the `sandbox ▸ workflow ▸ agent` skeleton (every other kind)
> defaults expanded. This is a **per-kind default**, so a streaming agent arrives
> collapsed with no per-frame seeding. A default-collapsed agent whose subtree
> **failed auto-expands** so a `✗` is never hidden behind a closed agent (mirroring
> the failed-leaf body auto-expand); the rollup still surfaces the `✗` on a
> collapsed agent regardless, so nothing is lost either way.
>
> To express both "collapse this anyway" and "expand this anyway" the node-id
> collapse **set** became a signed **override map** `BTreeMap<u64, bool>`
> (`id → collapsed?`, `UiState.tree_overrides`): **absent** = the per-kind default
> (with the failure auto-expand), **present** = the user's explicit choice, which
> **wins over both** the default and the failure auto-expand. Precedence is
> `override > failing-subtree > per-kind default` — the only ordering that lets an
> agent you opened stay open across streaming frames *and* auto-reveals a failure
> you have no opinion on. `E`/`A` (expand/collapse-all) write explicit overrides on
> every parent (so `E` opens even default-collapsed agents), rather than clearing
> the map. The single-DFS clamp==render walk is unchanged (`is_row_collapsed` is
> the predicate the one `flatten` reads).
- **The rail** is `{out:>7}  {took:>6}  {st:1}` — 17 columns, right-flush. A cell
  is either *ongoing* or a *real value* — there is no "not applicable → dash"
  third state. **Running** → `out` blank, `took` ticking (`now − at`). **Closed**
  → the real measurement, and *"nothing happened" is a number*: `out` is **cost**
  on Workflow/Agent nodes (`$0.00` incl. zero, blank when unknown), `N ln`/`0 ln`
  on Cmd/Tool nodes (a silent command is a real `0 ln`), `+N −N` on edits
  (`OutSize::Diff`); `took` is `elapsed_ms` (incl. `0.0s`) for **every** closed
  kind — a `Sleep`, an `Fs` edit, a container all took real time. A kind with no
  metric of its own (a `Sleep`'s output, a container's line count) is **blank**;
  a **skipped** (`⊘`) or **`Unknown`** node never measured, so it too is blank.
  `st ∈ ✓ ✗ ⋯ ⊘` plus a **recovered**
  marker — a node that failed and was then retried green — so the `bcx` flake in
  the target render stays visible at the top level instead of vanishing behind a
  clean retry. **Status propagates up**: a collapsed parent shows the **worst**
  descendant status.
- **Narrow-pane and truncation.** The log view has neither policy (it wraps,
  never truncates: `crates/tui/src/logview.rs:12-13`). The rail needs both. When
  the pane is too narrow, **shed `OUT` first, then `TOOK`, keep `ST` last** — the
  outcome column is the one you cannot afford to lose.
- **Running nodes show *elapsed*, not a count.** A node that has not closed cannot
  report `16 ln` — the size isn't known until the child exits. This is precisely
  why `TraceEvent::Closed` carries `out`/`elapsed_ms` and `Opened` does not.

## Decision — 8. The pure-core boundary — restate it

The tui pure core (`crates/tui/src/lib.rs:9-18`) has **zero** `ratatui`
dependency; only the shell touches `ratatui`/`crossterm`. So the tree's rows must
be **neutral typed values** — `(kind, status, cost, elapsed, out)` — that the
shell maps to spans, exactly the `layout::Row` + `RowKind` + `shell::row_cell`
idiom already in force, and precisely why `Row.fail_count: u64`
(`crates/tui/src/layout.rs:113`) is a plain count the shell colours rather than a
pre-styled span. The trace rows follow that boundary; no sibling change may leak a
`ratatui` type into the core to render one.

## Decision — 9. Node-scoped log bodies under an expanded leaf

The run tree shows *that* a `Cmd`/`Tool` leaf failed but not *why*. To show a leaf's own
output beneath it, a log line must know which node produced it — the trace channel and the
log channel are deliberately independent seams, so this is a **join**, not new machinery: the
node id on one side, the log line on the other.

- **The tag.** `proto::Log`, the tui `LogLine`, and the ring `LogEntry` each grow
  `node: Option<u64>` (additive, `#[serde(default, skip_serializing_if)]`, no `PROTO_VERSION`
  bump — see the ADR-0063 amendment). The engine `LogSink` seam grows a **defaulted,
  node-blind** `write_line_tagged(stream, line, node)`; only the sinks that mint a wire/ring
  line (`ChannelLogSink`, `BroadcastLogSink`) and the one decorator above them (`RunFileTee`)
  override it. The `run_cmd` producer path (`system::pump_to_sink`) threads `ctx.trace_node`
  — the `Cmd` node the interpreter's bracket opened — so each child line carries the leaf that
  emitted it; a line outside any node (daemon narration) carries `None` and renders as today.
- **Onto the wire.** A leaf's child output must reach an attached `afkd top` under a daemon
  (where it is otherwise `run.log`-only, ADR-0059). The daemon `child_sink` is tapped with the
  log broadcast **over the tee's `file_sink()`** (which excludes the console `base`), so the
  child firehose fans out tagged **without** re-entering the journal — see the ADR-0059
  amendment.
- **Index by node.** No side index: `LogEntry.node` + a filtered walk over the one 2000-entry
  ring. Drop-oldest eviction means an aged-out node's lines are simply gone from the walk — it
  shows nothing, never another node's lines, with zero desync surface.
- **The body rows.** A leaf (`Cmd`/`Tool`, no children) shows a body when it `Failed`/`Killed`
  (**auto-expand** — the line you opened the view for) **or** its id is toggled into a
  per-session `tree_body_expanded` set (`shown = failed || in-set`). The body is the first
  **5** lines the ring holds for that node, then a dim `… N more` elision row. Body rows
  **truncate** with a trailing `…` (never wrap — one node/leaf-line, one row, width-independent;
  the full text stays in the log view). They draw a `▏` bar at the leaf's *content* depth — never
  in a gutter `│` column, so the two never read as one thing — and carry no OUT/TOOK/ST rail.
- **One walk (the desync trap, one level down).** `model.tree_rows()` returns a single
  `Vec<TreeVisibleRow>` (`Node`/`Body`) that interleaves the bodies; it is the one sequence both
  the scroll clamp (`.len()`) and the renderer read, so the counts are equal by construction.
  The cursor stays **node-scoped** (body rows are never selectable): it navigates
  `tree_node_rows()` and re-clamps against the full walk.
- **Jump to the full output.** `Enter`/`Space` on a leaf toggles its body; `h`/`l` hide/show it
  for symmetry; `o` on a node opens the **log view frozen at that node's first line**
  (`logview::first_row_of_node`) — the place a full diff is read — not at the tail.

## Alternatives rejected

- **Add methods to `Reporter` instead of a new `TraceSink` seam.** Rejected on
  **prune-class** grounds (decision 1/4): `Reporter` events are lossless — a drop
  desyncs the client's service-state fold and costs the client its connection —
  while trace nodes are lossy. The two disciplines cannot share one channel;
  bolting trace onto `Reporter` would force high-volume, loss-tolerant events down
  the lossless drop-the-client path. A separate seam keeps each on its own prune
  class.
- **Re-parse the `tool: …` log strings client-side.** Rejected as **fragile and
  blind**: the structure would be reconstructed by pattern-matching narration text
  that was never meant to be a data format, and it would see nothing that the
  [ADR-0035](0035-stream-child-output-to-service-log.md) decoder already drops
  (noise frames render **nothing**). Every fact the tree needs — tool-use id,
  result byte length, `is_error`, cost, duration — exists structured *before* the
  `format!`; parsing it back out of the string is strictly lossier than emitting
  it at the source.
- **A daemon-side trace ring with snapshot backfill.** Rejected on **unbounded
  daemon state** and the [ADR-0063](0063-log-lines-on-the-control-wire.md)
  precedent (decision 5): it adds new per-service state the daemon must bound and
  evict, and it puts a multi-hundred-KB snapshot on a fresh client's first frame.
  Live-only attach — an empty tree that fills forward — costs only the pre-attach
  history, which the log pane already forgoes.

## Consequences

- **Sibling order under `in_parallel` is nondeterministic.** The id counter is
  raced by the scoped branch threads (decision 3), so children render in *open*
  order, not a stable declared order. The tree makes this visible rather than
  faking a total order the engine does not produce.
- **`foreach`/`map` can never be trace nodes.** The loop pass erases them before
  lowering (`crates/config/src/loops.rs`; the interpreter arm is `unreachable!`,
  `interp.rs:1151`), so no node kind represents a loop and no sibling change should
  try to emit one — the expanded iterations show up as their own body nodes.
- **Attach mid-run shows nothing prior.** Live-only attach (decision 5) means a
  `top` that connects mid-fire sees only the nodes opened after it attached; the
  earlier part of the current run is not backfilled. This mirrors the log pane's
  attach-point scrollback and is the deliberate price of keeping no daemon-side
  ring.

## Relationships

- **[ADR-0006](0006-provider-architecture.md) (vendor-blind core).** The
  `TraceNode`/`NodeKind`/`TraceEvent` types name no vendor; all Claude-specific
  projection stays in `crates/claude` (decision 2), exactly the §3/§5 boundary.
- **[ADR-0024](0024-interactive-tui-dashboard.md) (the `Reporter` observer
  seam).** `TraceSink` is a third sibling of the read-only `Reporter` seam this
  ADR introduced — same fire-and-forget, no-op-default ownership shape, a new
  handle on `RunContext`.
- **[ADR-0027](0027-log-capture-seam.md) (the `LogSink` seam).** `TraceSink`
  mirrors `LogSink`'s trait-in-the-backend-leaf ownership (decision 1) and its
  **lossy** broadcast discipline on the wire (decision 4); the tree renders beside
  the log pane this ADR created.
- **[ADR-0035](0035-stream-child-output-to-service-log.md) (stream decode).** The
  facts the tree needs are the ones the stream decoder currently `format!`'s into
  text and drops (`stream.rs:116`, cause 6); the vendor-side `Tool`-node
  projection extends this decoder rather than re-parsing its output.
- **[ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md) (traceable
  runs).** The run tree is the live, in-`top` counterpart to the per-run
  `run.log` — the same fire, structured for the eye instead of the file.
- **[ADR-0060](0060-client-server-split-and-afkd-top.md) §3 (the wire).**
  `Frame::Trace` is an additive frame variant riding the `#[serde(other)]`
  catch-all with **no `PROTO_VERSION` bump** (decision 4), the case §3 reserves
  the no-bump rule for.
- **[ADR-0063](0063-log-lines-on-the-control-wire.md) (the lossy-frame
  precedent).** Trace takes the same live-only, drop-the-frame-keep-the-client
  discipline this ADR set for log lines on the control wire — no daemon-side ring,
  attach fills forward (decisions 4 and 5).
- **[ADR-0066](0066-service-groups-and-tree-view.md) (the existing tree).** The
  run tree reuses that ADR's collapsible-tree machinery — the `⊞`/`⊟` glyphs, the
  `TREE_CONNECTOR_*` consts, the `Enter`/`Space`/`h`/`l` collapse keys, the
  per-session client-side collapse set — and adds a second collapse set keyed by
  node id (decision 7).

## Non-goals

The implementation of any of the above (each is a sibling change); the exact
`claude`-side tool projection (which `input` key becomes a `Tool` node's label —
lives in `crates/claude`, deferred); the daemon-side protocol bytes beyond the
`Frame::Trace` shape; a headless run-tree path (`afkd status` / `run.log` stay as
they are). Named here only so a sibling change does not read them into this ADR's
scope.
