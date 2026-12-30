# ADR-0080 — The daemon samples the host load; the wire carries it as periodic telemetry

Status: accepted; **implemented**, 2026-09-06; amended 2026-09-06 (§2: the fill bars become
four elastic trend lanes, drawn from a client-side ring against one shared net scale); amended
2026-09-08 (§2: the client draws the strip against its **held render clock**, and the trend
rung's values are fixed-width); amended 2026-09-15 (§2: the strip is left-anchored at every
width, the lanes stretch to fill the pane and the client's ring deepens to 256); amended
2026-11-07 (§2: at 24-bit each lane sits on a chip in a hue of its own; weight alone below it).
`afkd top`'s list view grows a one-line **host-load strip** under the title bar —
`CPU ▃▃▃▄▃▃▃▃  38% · Mem ▅▅▅▅▅▅▅▅ 9.7G/16G · Net ↓▇▅▃▂▂▂▂▂ 1.2M/s ↑▂▂▂▂▂▂▂▂  88k/s` — fed by a
`/proc` sampler that runs on the **daemon** and a new `Meta` frame broadcast once a second.
Two things are decided here: **who samples**, and **what kind of frame the control wire is
now allowed to carry**.

## 1. Context — the dashboard says nothing about the machine

The title bar carries afkd's own identity and telemetry, and everything under it is one row
per service. An operator watching an agent chew through a repo cannot tell from the board
whether the box is out of CPU, out of memory, or saturating its uplink — and under
`afkd @host:port top` ([ADR-0079](0079-at-host-target-selector.md)) the box in question is
not even the one their terminal runs on.

Nothing in the tree sampled the host before this: the only production `/proc` reader was
`afkd_system::cgroup` (cgroup membership). So this is new plumbing end to end — a sampler,
a frame, a strip.

[ADR-0070](0070-next-column-supersedes-activity-sparkline.md) shed the activity sparkline
for occupying cells while saying nothing. That is the bar this strip clears: three live
numbers, always changing, that no other surface carries.

## 2. Decision 1 — the daemon samples, the client only renders

`afkd top` is always a **client** ([ADR-0060](0060-client-server-split-and-afkd-top.md)
[D3] retired the in-process dashboard), so a dashboard that read its own `/proc` would
report the wrong machine the moment anyone attached over TCP — the numbers would silently
describe the operator's laptop while the board described a server.

- The sampler is `afkd_system::hostload` — pure parsers over `/proc/stat`,
  `/proc/meminfo` and `/proc/net/dev` plus a thin effectful reader, on `cgroup.rs`'s split.
- It is **constructed in exactly one place**: the daemon's `run_headless`, on a thread beside
  the pool controller's tick, owned by a `StopToken` flipped when the supervisor drains.
  That single construction site is what actually guarantees the numbers are the daemon's; no
  test can prove the absence of a second sampler, but a one-module reference set can be read.
- The client folds the five numbers onto its model and renders them. It samples nothing.

Consequences worth recording:

- **Cadence is the dashboard's own.** The daemon samples at 1 Hz — the shell's
  `HEARTBEAT_CADENCE`, and the tick the pool controller already runs at — **and the client
  draws the strip against its held render clock**, so the lane advances on the heartbeat and a
  mid-second repaint (a badge flip, a keypress) redraws the *same* strip: the quantization
  every other `now`-fed cell already gets (elapsed, ages, countdowns). Each reading is the
  **instantaneous** one-second delta: no smoothing, no moving average, no decay, exactly as
  `top -d 1` reports. The residual, so nobody chases it: a cell is **one arrival**, never one
  second, so a second in which no reading arrived leaves the lane still rather than drawing a
  hole — and no sample is fabricated to fill one.
- **Blank, never stale.** The client blanks the strip once its reading is older than three
  cadences at the render instant, and while the board is frozen behind the disconnected
  overlay (where the render clock itself stops advancing, so age alone would freeze too). A
  daemon that goes away, a daemon too old to send the frame, and a `/proc` that stopped
  parsing all end at the same blank row rather than at a frozen number that looks live.
- **The interface sum counts each byte once.** The network rate sums only the physical
  interfaces, those the kernel gives a `device` link under `/sys/class/net` (ethernet, wifi,
  wwan, a VM's virtio NIC). Every byte that enters or leaves the host crosses one of them
  exactly once, while `lo`, a tunnel, a bridge, a `veth` pair, a bond, a VLAN or a dummy would
  count it again on each hop. No interface picker and no heuristic: the kernel says which
  interfaces are hardware. A host with none, such as a container whose `eth0` is a `veth`,
  sums every interface but `lo`, since the strip would otherwise read zero.
- **No new colour.** The strip is `DIM` throughout except **each lane's newest cell and the
  value it produced**, adjacent and both at normal weight — the grayscale ladder
  `docs/tui-style.md` §5 permits, and the eye lands on "now" without a second hue. No
  threshold ramp: colour in afkd means one thing (red = broken, cyan = Busy), and a load
  reading may not invent a second vocabulary. It therefore reads identically under `NO_COLOR`.
  This holds below 24-bit. The night look (a `COLORTERM` of `truecolor` or `24bit`) puts each
  lane on a chip with bars in a hue of its own, as `docs/tui-style.md` §5 describes; the scales
  do not move, and no hue there is a threshold.
- **The history is the client's, in RAM.** The daemon still sends one instantaneous delta a
  second and nothing more (§3); the *trend* is the client's own bounded ring of the readings
  that arrived — at most 256 deep, never persisted, never on the wire. It is walked back from
  the newest and **cut at the first gap** wider than three heartbeats, so a suspend, a restart
  or a reattach never draws a slope across a hole and no sample is ever fabricated. A blank
  cell in a lane means one thing only: no history yet. Each lane is as wide as the pane can
  afford after the text (6..=256 cells), so a wider terminal buys more history rather than a
  wider mark. The row is **left-anchored at every width**, starting at column 0 exactly like
  the title above it and the rows below it: the one cell four equal lanes cannot divide — and
  any surplus above the cap, past a 1073-column pane — is left undrawn on the *right*, where
  it is the pane's own background, rather than parked on the left where it reads as an indent.
  The lanes are sized against a **fixed-width** text: every variable value is padded to four
  cells (`docs/tui-style.md` §4), so a rate crossing a magnitude cannot shift the row sideways
  and re-slice all four lanes to a different depth of the ring.
- **The net lanes autoscale; cpu and mem do not.** cpu and mem index the eighths ladder
  against an absolute `0..=100`, so a box flat at 28% memory all day *looks* flat. The two net
  lanes share **one** scale — the smallest power of two at or above the largest rx or tx in
  the drawn window, never below 16 KiB/s — which is btop's `net_auto`/`net_sync` rule. Rates
  span six orders of magnitude, so any fixed rung set pegs a server and pins a laptop; the
  floor is a *noise* floor, not a guess at the link speed, so a host whose ceiling is 12 kB/s
  still draws its own shape while keepalive dribble cannot fill a lane. The power-of-two
  rounding is what holds a lane still as the peak scrolls off, and one shared scale is what
  keeps a download ten times its upload drawn ten times taller. `█` means "top of the current
  octave", never "saturated link" — the printed rate is the anchor.
- **The list's band grows to three rows** (title · strip · spacer); every other view keeps its
  two. The strip row is reserved whether or not a sample has landed, so the board never jumps
  a row when the first one arrives. The blank spacer still sits directly above the body in
  every view — the list alone carries one extra chrome row above it.

## 3. Decision 2 — the wire grows a periodic telemetry frame

Every `Meta` variant before this was **event-driven**: something happened (a reload, a drain,
a mint, an answer to a query) and a frame was sent. `Meta::HostLoad` is the first frame the
daemon sends because a second elapsed. That is the change of kind worth a record.

- **Additive, so no `PROTO_VERSION` bump** — the rule `Meta::Spawned` and `Frame::View`
  already rode ([ADR-0060](0060-client-server-split-and-afkd-top.md) §3,
  [ADR-0069](0069-no-backward-compat-before-1.0.md)). An older peer decodes it to
  `Meta::Unknown` and ignores it.
- **Broadcast, never logged.** It is telemetry, not an event: the daemon log (ADR-0065)
  records what happened, and "the CPU was 38% one second ago" is not that. Losing a frame
  costs nothing — another lands next second — so the fan-out prunes a full client exactly as
  every other broadcast does.
- **Sampled regardless of who is watching**, so the delta after a quiet stretch is still
  "now" and not a multi-hour average. The broadcast itself is a no-op with no clients
  attached.
- **Seeded on attach, after the snapshot.** The host retains the serialized line and replays
  it onto a new client's seed queue *after* its `Meta::Snapshot`, so the strip is populated at
  attach instead of blank for a cadence — and the client's attach classifier, which requires
  the snapshot to be the very next frame after the welcome, is not breached.
- **The scripted clients grow no arm.** `afkd stop` and its siblings ignore any frame that is
  not their business (`_ => Verdict::Ignore`), and a load frame does not count as the daemon
  answering about their service, so it cannot satisfy their accept deadline. `afkd status`
  skips unknown frames in its read loop. Both now meet load frames on their own connections;
  their existing catch-alls are the mechanism, and adding a `HostLoad` arm to either would be
  the bug rather than the fix.

## 4. What this does not do

No load average, no disk, no per-core breakdown, no swap, no per-process (afkd's own) usage,
and no interface picker. No config knob — the strip is always on. The run and info views keep
their own title bands: the strip is global chrome and the list is where global chrome lives.
`status.json` and `afkd status` are untouched.
