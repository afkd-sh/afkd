# ADR-0063 — Log lines on the control wire

Status: accepted; **implemented**. 2026-07-12. This was a **design-only** record at
authoring — the ADR came first, the implementation later — the `log` frame ships as
`Frame::Log` / `LogStream`. It **amends**
[ADR-0060](0060-client-server-split-and-afkd-top.md): the control socket carries a
**third** engine seam — ADR-0027's log-capture `LogSink` — as a new `log` message
`type`, so `afkd top` renders a live log pane instead of a permanently empty one.
Builds on [ADR-0027](0027-log-capture-seam.md) (the `LogSink`/`LogRing` seam the pane
reads), [ADR-0059](0059-headless-observability-and-claim-reaper.md)
(`--log-format=json`, the JSONL idiom this reuses) and
[ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md) (the per-run
`run.log`, the durable history the wire deliberately does **not** replace). It
**unblocks** the `afkd -i` removal ADR-0060 §1 designs — without a log seam on the
wire, that removal would silently drop the dashboard's log view.

## Context

[ADR-0060](0060-client-server-split-and-afkd-top.md) §2 bounds the control socket to
**two** engine seams "and nothing else": outbound `Reporter` calls become `event`
messages, inbound `ServiceControl` becomes `command` messages, and §3 spells the
taxonomy as three `type`s (`event`/`command`/`meta`). That boundary is too tight.

The dashboard's log pane is fed by a **third**, distinct engine seam. ADR-0027's
`LogSink` is its own trait — **not** folded into `Reporter` — and the in-process TUI's
`ChannelLogSink` transcribes each already-`[name]`-prefixed child line onto a channel
into a per-service bounded `LogRing`, which the ADR-0025 `l` log view scrolls. That seam
never touches the `Reporter`/`ServiceControl` pair ADR-0060 put on the wire, so a `top`
attached to the ADR-0060 socket as designed would fold `event`s into service state and
`command`s outbound, but see **no log content at all**: the `meta` attach snapshot seeds
service *state* only. The log pane would be permanently empty.

That makes the log seam a blocker for ADR-0060 §1's **hard removal** of `afkd -i`. The
in-process dashboard shows a live per-service log with scrollback today; removing `-i`
without carrying the `LogSink` across the socket would silently drop a feature the
dashboard has, not move it. This record decides whether the log seam crosses, as what,
what a late-attaching client sees, how it behaves under log volume against ADR-0060 §4's
never-back-pressure rule, and its disclosure posture over the ADR-0060 §6 plaintext-v1
TCP endpoint — then widens ADR-0060 §2/§3 to match.

Where the log ring lives matters to the late-attach decision below: the `LogRing` is a
front-end structure in **`afkd-tui`**, not the engine. The headless daemon keeps **no**
per-service log ring — its default `StdioSink` writes each line straight out (or, under
ADR-0059, a per-line `JsonSink`) and retains nothing.

## Decision

### 1 — The log seam crosses the wire as a fourth message `type`

The wire mirrors engine seams **1:1** (ADR-0060 §2: `event` = `Reporter`, `command` =
`ServiceControl`). `LogSink` is a *distinct* engine seam (ADR-0027), so the honest
mapping is a distinct **`type: "log"`** frame — **not** an overload of `event`. The
taxonomy becomes four: `event` / `command` / `log` / `meta`.

The payload is the thin line the sink transcribes today: the owning **service**, the
already-`[name]`-prefixed **line text**, and its **stream** (stdout/stderr) — the same
information `ChannelLogSink` puts on its in-process channel now, e.g.

```json
{ "type": "log", "service": "deploy_stage", "stream": "stdout", "line": "> workflow coder - step 2/4 implement" }
```

The client folds each `log` frame into its per-service `LogRing` **exactly** as the
in-process `ChannelLogSink` does, so the `l` view is unchanged above the seam. (Field
spellings are illustrative, as in ADR-0060 §3; the normative parts are the `type`, the
1:1 seam mapping, and that the payload is the sink's existing transcription — no new
render vocabulary.) A distinct `type` stays additive under ADR-0060 §3's skew rule: an
older `top` ignores an unknown message `type`, so a newer daemon emitting `log` never
breaks it.

> **Amendment (ADR-0068 node tag).** The `log` frame grows an optional `node: Option<u64>`
> field naming the run-tree node that emitted the line, so the client can scope a leaf's own
> output beneath it in the run tree. It is **additive and forward-compatible** — serialized
> with `#[serde(default, skip_serializing_if = "Option::is_none")]`, so a `None` node writes
> no key and an older daemon's frame (no `node`) still decodes to `None`. **No `PROTO_VERSION`
> bump** (it stays `1`), matching the same additive path `ServiceState.group` (ADR-0066) took.
> The engine seam grows a defaulted, node-blind `LogSink::write_line_tagged`; only the minting
> sinks (`ChannelLogSink`, `BroadcastLogSink`) and the one decorator above them (`RunFileTee`)
> carry the tag through.

### 2 — Late attach is live-only tail; no log backfill

A freshly-attached `top` starts with an **empty** log pane and fills from the next line
forward. The ADR-0060 §3 seed `meta` snapshot continues to backfill service **state**
only, never log content. Rationale:

- **No daemon-side ring to replay.** The `LogRing` lives in `afkd-tui` (§Context); the
  headless daemon keeps no per-service log history. Backfill would mean new, unbounded
  daemon-side state that exists today for no one.
- **The seam is lossy by contract.** ADR-0027's ring is drop-oldest and its channel
  drops on backpressure, so a "backfill" would promise a completeness the seam never
  had.
- **Durable history already exists off the wire.** ADR-0059's `--log-format=json` stream
  and ADR-0050's per-run `run.log` are the replayable record. The wire is *live tail*;
  the files are *history*.

This is the **one** behavioural gap versus in-process `-i`, which held scrollback back to
supervisor start. The narrowing is **deliberate and documented**, not an oversight: a
`top` attaching to a long-running daemon sees no scrollback until the next line, and is
pointed at the ADR-0059/0050 file logs for what came before. Rejected (deferred, not v1):
a bounded daemon-side replay ring — a clean follow-up if the gap proves annoying, named
in Non-goals.

### 3 — Best-effort under log volume: the log frame is dropped, the client is not

Extend ADR-0060 §4's broadcasting-`Reporter` rule with a broadcasting **`LogSink`**
sibling: serialize each line **once** and write it **non-blocking** to every attached
client. A client whose socket buffer is full has its **log frame dropped** — consistent
with ADR-0027's already-lossy channel — while the connection is dropped only if it is
**dead or erroring** (the §4 rule for events).

The asymmetry is principled: **logs may be dropped without dropping the client** because
they are lossy *by contract*, whereas an `event` carries state whose loss would desync a
client's fold. The supervisor hot path is **never** back-pressured: the per-client write
is non-blocking, so ADR-0027's engine contract ("the sink must never block or fault a
fire") holds across the socket exactly as it holds across the in-process channel. Under a
log flood the slow client loses lines, not liveness, and the fire never stalls.

> **A third frame family now shares this lossy prune class.** ADR-0068 adds a fifth
> `type: "trace"` frame (the run-tree `TraceSink` seam) that takes this exact rule —
> **drop the frame, keep the client**, live-only with no daemon-side ring — because a busy
> agent bursts trace nodes and the client's fold reconciles the loss. So `log` and `trace`
> are the two lossy outbound families; `event` is the one lossless family whose overflow
> severs the connection.

### 4 — Disclosure over TCP: ADR-0060 §6's posture, sharper for logs

Log payloads are **arbitrary child stdout/stderr** — higher sensitivity than the
structured event set, since a child can print tokens, API responses, or secrets. Over
ADR-0060 §6's v1 plaintext TCP they cross **in the clear**, so that caveat applies with
extra force. No new mechanism is introduced: `log` frames ride the **same authenticated
channel** as events, and the password that gates *attach* (§6) gates log reads
identically; the default UDS never leaves the host. TLS remains the deferred follow-up,
TCP stays opt-in and loopback-by-default, and a tunnel / TLS-terminator is recommended
for a TCP endpoint.

The daemon does **not** redact log lines in v1 — redaction is a non-goal (below), so the
disclosure surface over a plaintext TCP endpoint is the **raw child output**. An operator
exposing `bind { listen }` on an untrusted network must front it accordingly.

> **Amendment (2026-07-22, `feat(top): serve the run-tree backfill to a TCP client`).** A TCP
> attach now also carries **historical** run-tree nodes: the daemon reads each service's recent
> persisted `trace.jsonl` files and bursts them to the attaching client
> ([ADR-0068](0068-run-trace-seam-and-run-tree.md) decision 5's remote amendment). This is
> **not a new class of exposure** — trace nodes are the same command labels and details that
> already cross live, and the posture above is unchanged in every respect: the same
> password-gated channel, no separate gate, no redaction, TCP still opt-in and
> loopback-by-default with a tunnel recommended. What it widens is *how much* a **single
> attach** discloses: previously an attacher who reached an authenticated endpoint saw only
> what happened next, now it sees the bounded recent history of every service at once. Recorded
> so the tradeoff is explicit rather than implied. (The **log** backfill is deliberately not
> served, so a remote attach still discloses no historical `run.log` content.)

### 5 — Amend ADR-0060 §2/§3

"The two seams … and nothing else" becomes **three** seams
(`Reporter` / `ServiceControl` / `LogSink`); §3's "Three `type`s" becomes **four**
(`event` / `command` / `log` / `meta`), with the log-seam specifics forwarded to this
record. This is a **boundary widening**, not a capability change to the existing two
seams: the transport, handshake, auth, and fan-out of ADR-0060 are unchanged, and the
broadcasting `LogSink` sits in the same **app-layer backend** module as the broadcasting
`Reporter` (ADR-0060 §4), outside `afkd-engine`, so the engine core stays serializer-free
(ADR-0059 rule intact).

## Consequences

`afkd top` renders a live per-service log, so removing `afkd -i` (ADR-0060 §1) moves the
dashboard's log view onto the socket rather than dropping it — this record is what
unblocks that removal. The wire now carries three engine seams behind four message
`type`s; the fourth is additive and forward-compatible (an older client ignores it). The
follow-up implementation has nothing left to design: the `log` frame shape, the
broadcasting `LogSink`'s placement (app-layer sibling of the §4 broadcasting reporter),
the live-only attach, the drop-the-frame-not-the-client rule, and the disclosure posture
are all fixed here — only `proto.rs`/host code remains. A third-party client reads logs
off the documented JSONL wire like any other `type`. The accepted cost is a milder
"empty log pane" on attach (§Decision 2): a `top` sees no scrollback until the next line,
with the ADR-0059/0050 file logs as the history of record.

> **Note (2026-07-16, `feat(top): seed run tree, activity peek, and log view from
> persisted trace.jsonl/run.log on attach`).** The "milder empty log pane" cost above is
> now softened for the **local** case: a UDS `afkd top` tails each not-busy service's
> latest `run.log` into its log view on attach — the log analog of the trace backfill
> ([ADR-0068](0068-run-trace-seam-and-run-tree.md) decision 5's amendment), same
> local-only, completed-run, read-on-demand discipline. Still **no daemon-side replay
> ring** (the deferred follow-up below is untouched): the durable file is the only source.
> The tail is byte-bounded (the last `LOG_RING_CAPACITY` physical lines) and the stamp
> prefix is split off for correct time rendering; the persisted `[service]`/narration tag
> is kept as written (re-running it through the live sink would re-stamp/re-time it).

> **Amendment (2026-07-20, `fix(top): backfill a busy service's log too, behind an
> idempotent ring seam`).** The note above's **not-busy-only** restriction is lifted: the
> local attach now tails **every** service's latest `run.log`, busy included. The
> restriction existed only because the ring had no idempotent key, so a busy service's
> in-progress transcript overlapped its own live tail — and it cost exactly the case the
> backfill exists for, a client attaching mid-fire seeing a fully-populated run tree beside
> an empty `Log · all` (and staying empty while a quiet in-flight step produced nothing).
> The ring now **has** the key: [`LogSeam`](../../crates/tui/src/logring.rs), armed by a busy
> service's backfill with the tail it just pushed and consulted by `apply_log` as its first
> act — the log's analogue of `TraceTree::open`'s same-id `Opened` no-op. The overlap is
> structurally a contiguous suffix of the tail matching a contiguous prefix of the live
> stream (one write order, two readers), so consuming forward through the first match drops
> exactly it and then disarms. The key is the line **text**: the two stamps for one source
> line come from two independent clock reads (`StampingSink` on the file branch, the client's
> capture on the live one) and are never equal, so they cannot participate. The honest cost:
> a service emitting the *same* text repeatedly across the seam can over-drop, bounded by
> `SEAM_GUARD_LINES`. An offset- or sequence-keyed wire would be exact, but needs a per-line
> offset threaded through `RunFileTee`/`StampingSink` plus a new `log` frame field — deferred,
> and recorded on `LogSeam` so a later slice can upgrade the key. The backfill also now routes
> each tailed line through the live path's own `sanitize_log_line`, so one source line reaches
> the ring as byte-identical text whichever path delivered it (asserted in `app::parity`); the
> stamp split and the verbatim `[service]`/narration tag are unchanged.

## Open questions — resolved

| Open question | Position taken |
|---|---|
| Does the log seam cross the wire, and as what? | **Yes** — a fourth `type: "log"` frame, 1:1 with the `LogSink` seam (ADR-0027), not an overload of `event`. |
| Late attach: backfill or live-only? | **Live-only tail.** No daemon-side replay ring; the `meta` snapshot seeds state only; history lives in the ADR-0059/0050 file logs. |
| Best-effort under log volume? | **Drop the log frame, not the client** (logs are lossy by ADR-0027 contract); a dead/erroring client is still dropped per §4; the supervisor is never back-pressured. |
| Disclosure over v1 plaintext TCP? | **ADR-0060 §6 posture, sharper** — raw child output crosses in the clear; **no v1 redaction**; TLS deferred, TCP opt-in + loopback-default + tunnel recommended. |
| Backfill ring later? | **Deferred**, not v1 — a bounded daemon-side replay ring is a clean follow-up if live-only proves too thin. |

## Non-goals / deferred

Bounded so the implementation is clean:

- **The implementation itself** — this record is ADR-only; no source lands here. The
  `proto.rs` `log` frame and the broadcasting `LogSink` are the follow-up change ADR-0060
  §1 depends on.
- **Daemon-side log backfill / replay ring** — deferred (§Decision 2). Live-only is v1;
  a bounded replay ring is the named follow-up.
- **Log redaction / secret scrubbing** — a non-goal (§Decision 4). The wire carries raw
  child output; TLS + reverse-proxy posture (below) is the exposure control, not
  content filtering.
- **TLS / transport encryption** — owned by ADR-0060 §6's named follow-up ADR, not this
  record; v1 log frames are plaintext over TCP like every other frame.

## Relates / builds on

- **[ADR-0060](0060-client-server-split-and-afkd-top.md)** — the control socket this
  amends: §2 (seam boundary), §3 (message taxonomy / skew rule), §4 (broadcasting
  reporter / never-back-pressure), §6 (auth & plaintext-v1 disclosure).
- **[ADR-0027](0027-log-capture-seam.md)** — the `LogSink` seam and its lossy,
  never-block-a-fire contract; the `ChannelLogSink`/`LogRing` the client reuses above the
  wire.
- **[ADR-0025](0025-tui-list-view.md)** — the `l` log view the `LogRing` feeds.
- **[ADR-0059](0059-headless-observability-and-claim-reaper.md)** — the JSONL idiom this
  reuses; `--log-format=json` as durable off-wire history.
- **[ADR-0050](0050-traceable-runs-per-run-scratch-and-file-logs.md)** — the per-run
  `run.log`, the replayable record live-only attach points at.
