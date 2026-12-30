# ADR-0059 — Headless observability + stale-claim reaper (JSON logs, `afkd status`, per-home lock, claim journal)

Status: accepted. 2026-07-11. **Implemented.** Tier-2 daemon hardening on top of
[ADR-0058](0058-headless-run-and-daemon-hardening.md)'s headless run: structured
(`--log-format=json`) logging, an `afkd status` surface, and a stale-forge-claim
reaper so a crash mid-fire is recoverable. Along the way it makes the run lock
**per-home** (was per-config) and untangles the overloaded `interactive` build flag —
which fixes a latent bug where a **headless webhook trigger never bound**.

## Context

ADR-0058 restored headless supervision but recorded three gaps: logs are plain text
(no journald/Loki story), there is no way to ask a running daemon what it is doing,
and a forge claim leaked by a crashed run is never released — the issue stays labelled
`afkd/claimed` and is skipped forever. All three close here, together with a per-home
running guard with a pid so two daemons cannot clobber the shared home.

## Decision

**1 — `--log-format=json`.** A new `LogFormat { Console, Json }` threads from the CLI
through `build_first`/`build_services`/`build_service`. `Json` mints a per-service
`JsonSink` (in `afkd-engine`, hand-rolled escaping — no serializer in the core) that
emits **one object per line to stdout** — `{ts, service, stream, message}`, `ts` a
local ISO-8601 stamp, `stream` the origin (stdout/stderr), `message` the line with the
`[service]` label dropped (it is a field) and its tag kept inline. Console (the
default) is byte-for-byte unchanged. JSON is headless-only (the TUI captures its own
view); the service-plan banner is suppressed so the stream is pure JSON.

**2 — `afkd status`.** A running daemon folds its `Reporter` events into a per-service
`StatusHandle` and writes `~/.afkd/status.json` atomically on each event (state,
fires/failures/errors, last-fire, breadcrumb, tokens/turns/cost). `afkd status` — a
read-only diagnostic like `validate`/`doctor`, taking no positional — reads that
snapshot **and the run-lock**: the lock is the liveness authority (a stale snapshot
from a crashed run never falsely reports "running"). Exit 0 when a daemon is running,
1 otherwise, so `afkd status && …` gates on liveness. Times are epoch-ms so the reader
renders **relative** ages ("up 2h14m", "last ok 8s ago") with no calendar library. The
snapshot's service set is kept in step with a live reload: an added service is seeded
**parked** (`stopped`) — whatever its `autostart`, because a hot reload inserts and never
arms (ADR-0028/ADR-0043) — and a dropped one is removed, so a reload-added service is
listed immediately rather than only surfacing lazily on a first fire it will never have.

**3 — stale-claim reaper (release-and-retry).** A `ClaimJournal` port
(`afkd-engine`, the sibling of `Reporter`/`LogSink`) with a file-backed impl
(`~/.afkd/claims.json`) records each forge unit **in-flight** when its claim is
won and clears it when the fire completes (success, failure, or caught panic). On
startup the journal **freezes the loaded set as crash victims**; each forge trigger, at
its first poll, releases its owner's victims on the remote (remove `afkd/claimed` +
clear assignees) and clears them — so the unit is **retried from the top** (not
resumed: resuming a mid-agent run is out of scope). Wired into all six forge triggers
(gitea/github/gitlab × issue + PR/MR) via a `ClaimTracker`; the shared journal is a
process-global installed by `run_headless` (read by the vendor factories), consistent
with the run-lock's process-singleton nature. The frozen-victim snapshot is what makes
a config reload safe: a reload that rebuilds a trigger never reaps a **live** claim,
because a this-run claim is in the live set, never the victim snapshot.

**4 — per-home run lock + pid.** The single-instance `flock` moves from the config
sidecar (ADR-0058) to `~/.afkd/lock`, keyed on the **home**: one `afkd` per `~/.afkd`, whatever config. It stamps its **pid**, so a rival's
refusal and `afkd status` name the running process. The per-home status snapshot and
claim journal (both single-writer) assume this. `running_instance_pid()` probes the
lock non-destructively for liveness.

**5 — untangle `interactive`.** The `interactive = sink_for.is_some()` flag conflated
"is the TUI", "is actually running", and "which line prefix". It is split into `tui`
(the capturing factory), `running` (`reporter.is_some()` — interactive **or** headless,
not the hermetic `validate`/`doctor` build), and the log format. `webhook_bind` now
keys on `running`, fixing an ADR-0058 regression where a **headless** webhook trigger
silently never bound its listener.

## Consequences

`afkd --log-format=json` feeds journald/Loki cleanly; `afkd status` gives an operator
`systemctl`-adjacent visibility without attaching a TUI; a crashed run's claimed issues
are released and retried on the next start instead of wedging. The three per-home files
(`lock`, `status.json`, `claims.json`) all sit beside the config in
`~/.afkd`, guarded by the one-daemon-per-home lock.

Out of scope (recorded): PR/MR reaping shares the issue path and is wired, but a forge
that leaks a claim afkd never journaled (e.g. a claim from a pre-0059 binary) is still
only cleared by a human. JSON covers service log lines; afkd's own operator notices
(the `supervising…`/drain lines) stay plain on stderr. Status is snapshot-on-event, so
a very rapid burst may lag by one event; there is no live socket (the Tier-3
daemon/client split remains future work). The `afkd_quit_and_restart` self-exec stays
the interactive path (ADR-0058 §5); missed wall-clock fires
([ADR-0016](0016-watch-daily-hourly-triggers.md)) are still silently skipped.

## Amendment (2026-07-13) — de-stutter the state filenames + stamp the exit

The three per-home state files lose their redundant `afkd.` prefix — the `.afkd/`
directory already says it: `afkd.lock` → `lock`, `afkd.status.json` → `status.json`,
`afkd.claims.json` → `claims.json` (the socket, ADR-0060, is de-stuttered alongside).
`afkd.conf` and the `*.conf` fragments keep their suffix — the config is the one file
a user names and shares, self-describing outside the directory.

These are simply *the* names — afkd has never shipped, so there is no installed base
with the old spelling and no migration to run ([ADR-0069](0069-no-backward-compat-before-1.0.md)):
a start binds `lock`/`status.json`/`sock`/`claims.json` and never looks for an `afkd.`-prefixed file.

> **Amended 2026-08-05 — the socket leaves this set.** [ADR-0060](0060-client-server-split-and-afkd-top.md)
> §4's control socket is `afkd.sock` again (a name read *outside* `.afkd/` keeps the stem;
> `.sock` alone is a type suffix, not a filename), so a start binds
> `lock`/`status.json`/`claims.json` **and `afkd.sock`**. The three state files above are
> unchanged, and there is still no migration ([ADR-0069](0069-no-backward-compat-before-1.0.md)).

`status.json` also gains `exited_ms` + `exit_reason` (`"graceful"`/`"forced"`), stamped
on a clean shutdown before the status handle drops. The file outlives the daemon by
design (the reader crosses it against the lock to report "not running (last seen …)"),
so a raw read of a dead daemon's file otherwise lied — services frozen mid-state with a
live-looking `pid`. A crash (SIGKILL/panic) still writes nothing, so the lock cross-check
stays the backstop; the stamp only makes the common (clean-exit) case honest.

## Amendment (2026-07-14) — keep the agent firehose out of the journal

Decision §1 sends **every** per-service line — afkd's own `[RUN]`/`[OK]` narration
**and** each agent's decoded turn-by-turn output and each `run_cmd`'s child
stdout/stderr — to stdout, hence to the journal under systemd. For a busy service
that is ~61k lines per day, dominated entirely by the **verbatim child
output** (a single leaked `thinking` frame is ~400 chars; a `git diff` tool result is
~160 lines). It buries afkd's own records — the few dozen lines an operator actually
wants — competes with every other unit for journald's disk budget, and is not even a
good copy: it is interleaved across all services with no run boundary, when the same
bytes already live per-run, stamped, and complete in that fire's `run.log`.

**Split the two by origin.** afkd's **own records** (narration, supervisor faults,
trigger diagnostics) keep riding stdout → the journal: `journalctl -u afkd -f -o cat`
stays a zero-setup live tail of what each service is *doing*, step by step. The
**verbatim child output** (the `run_agent` capture and the `run_cmd` drains) goes to
`run.log` **only** under a daemon. This pushes the line ADR-0065 already draws — *afkd's
records honor `--log-format`; child output is passed through as-is* — one step further:
the records are afkd's and belong in the journal; the child's firehose belongs in
`run.log`.

Mechanism: `RunFileTee` (the per-fire sink that fans stdout + this run's `run.log`)
exposes `file_sink()`, a handle onto the **same** `RunFile` that skips the stdout
branch. `ShellCommandRunner` gains an `output_sink` (the child drains) separate from its
narration `sink`; unset, the drains follow `sink`, so `with_sink(X)` alone still routes
child output to `X` (every existing caller unchanged). The composition root
(`build_service`) hands both the `run_cmd` drains (`with_output_sink`) and the
`run_agent` capture (`CapturedOutput.sink`) a **child sink** chosen by a pure
`child_output_sink(tee, to_stdout)`: `to_stdout` ⇒ the whole tee (stdout + file),
else ⇒ `file_sink()` (file only). `to_stdout` is `stdout().is_terminal()` — so a
by-hand foreground `afkd <config>` (stdout is a tty) still prints child output to the
terminal exactly as before, while a daemon (stdout is a journald pipe, not a tty) drops
it from the journal and it lives only in `run.log`. Because both handles write the one
`RunFile`, `run.log` stays byte-for-byte complete: record and child lines interleave
into it exactly as before, only the skipped stdout write differs.

Considered and rejected: (a) **do nothing** — the firehose actively drowns the daemon
records this very ADR put in the journal; (b) **drop stdout entirely under systemd** —
kills the zero-setup live tail with no replacement (you'd need a `current` symlink and
to know which run is live); (c) **a `--child-output=` flag** — a knob to avoid a
decision, and the tty gate already gives the two behaviours that matter automatically.

Consequences: the `afkd top` broadcast tap sits on the tee's stdout branch, so under a
daemon it shows narration but not the child firehose (the firehose is in `run.log`) —
consistent with the decision. `spawn_detached` long-running jobs use inherited stdio
(they never route through a sink) and so still reach the journal under systemd; they are
rare and not the firehose, left as-is. The systemd unit header and README are updated to
say the journal tail is the narration and the full transcript is in the run's `run.log`.

> **Amendment (ADR-0068) — the child firehose rides the wire (tagged), still off the
> journal.** The run-tree feature needs a leaf's own output at an attached observer, so the
> child branch now *also* fans out to `afkd top`. The **primary** decision of this amendment
> is untouched: the child firehose still never reaches the daemon's console/JSON `base` sink,
> so it stays out of the **journal** (the disk-budget concern). What changes is the
> *secondary consequence* above — the tap no longer sits *only* on the stdout branch. Under a
> daemon the `child_sink` construction wraps the tee's **file-only** branch
> (`RunFileTee::file_sink()`, which excludes `base`) in the log broadcast, so each child line
> lands in `run.log` (unchanged) **and** fans out to every attached client as a `Frame::Log`
> tagged with its trace node (ADR-0068). The journal decision holds because the tap is over
> `file_sink()`, not `base`; only the opt-in, lossy wire — live while a client is attached —
> now carries the firehose. The guard test `a_headless_daemon_fans_narration_and_tagged_child_output_to_afkd_top`
> pins both halves: the tagged child frame now fans out, and the child line is still absent
> from the daemon's own stdout.

## Amendment (2026-08-26) — the entry is cleared on delivery, not on fire end

Decision §3 clears a unit's journal entry when the **fire** completes ("success, failure,
or caught panic"). That is one moment too early. A fire ends with the vendor's *terminal
lifecycle* — the `on_done`/`on_fail`/park moment plus the lease release — and that half
talks to the remote, so it can fail on its own. A board that is unreachable for a few
minutes is enough to wedge a card this way: the card keeps its orphaned `[afkd-claim]`
comment (when the release is the only thing that could fail), or is stranded in a list its
own trigger never polls (when the `on_fail` move never lands). Nothing recovers either: the entry had already been cleared, and the
frozen victim snapshot means an entry this process leaves behind is invisible to its own
reaper until a restart.

**A unit is finished when its terminal state reached the remote.** Four changes:

- **`ForgeUnits::finish` returns a verdict.** `bool` — did the terminal state reach the
  remote? The spine carries it out of the `catch_unwind` in a flag that starts `false`, so
  a panic that skipped `finish` entirely reads as undelivered. Only the moment's own
  actions and whatever gates them enter the verdict; a best-effort wind-down step (a
  marker prune, a watermark, a backstop) does not. Gitea's park is the one composite arm:
  it delivers iff *both* the label swap and the `on_needs_input` extras landed, since a
  park whose swap failed leaves `afkd/claimed` standing.
- **A vendor may abandon a key back to its own reaper.** `ClaimJournal::abandon` keeps the
  key in-flight **and** grows the victim set — the single deliberate exception to §3's
  frozen snapshot. The guarantee it protects (a reload cannot reap a *live* claim)
  survives, because a key is abandoned only after its fire is over: by then it is a crash
  victim in all but the crash.
- **The reap runs every beat**, before the poll, rather than once per drive. With an empty
  victim set that is one journal read and zero remote calls, so a steady-state beat is
  unchanged; with an abandoned key it is the retry engine. The ordering is load-bearing:
  an owed lifecycle lands before the trigger claims anything new. Trello's `release_stale`
  gains a first arm that replays the *outstanding* actions (`apply_actions` now returns
  how many succeeded, so a `comment` that already posted is never posted twice) and then
  the lease; after five beats it drops the entry and takes the crash-victim reversal, so
  the card ends up in the list the trigger polls where a human sees it. The six forge
  vendors keep no such memory — their `release_stale` already *is* the recovery.
- **At most one retry per unit per process.** The recovery ends by returning the unit to
  the source list, so an unrecoverable lifecycle would otherwise re-claim it and re-run the
  whole agent every poll. The spine keys the cap on `unit_thread` (stable across re-claims,
  unlike `unit_key`, which carries the per-claim comment id): the second undelivered
  verdict releases the entry and says so, rather than abandoning again.

> **Amended 2026-11-10 — the strike counts per episode, and an unrun give-back is a
> verdict too.** Two bullets above have drifted from the spine, and they stay as written.
> *At most one retry per unit per process* is now at most one retry per **episode**: the
> spine adds the unit's claim to its `undelivered` set when a verdict is undelivered and
> removes it when one is delivered, so only a second undelivered verdict *since the last
> delivered one* releases the entry for a human. Only a run's own delivered verdict clears
> the strike; the reaper's replay does not. A unit that failed to deliver once, weeks ago,
> and has delivered a verdict since, has its next failure held and retried like a first
> one; a unit that has delivered nothing since its first strike is released on its next.
> The cap is keyed on `ForgeUnits::unit_claim`, the method the bullet calls `unit_thread`,
> under its present name. It defaults to `unit_key`, and a plugin trigger overrides it
> with the item's thread, else its key. The journal entry itself is still keyed on
> `unit_key`. *`ForgeUnits::finish` returns a verdict* still holds for `finish`, but the
> spine carries the verdict out of the `catch_unwind` as an `Option<Owed>` that starts at
> `Owed::Lifecycle`, not a `bool` that starts `false`. `None` is delivered, so a panic
> that skipped `finish` still owes the lifecycle. The verdict also covers the run that
> never started: when `before_run` (the `on_claim` hook) fails, the spine gives the claim
> back through `ForgeUnits::release_unrun`, and a give-back that does not land is
> `Owed::Release`, an undelivered verdict that takes the same strike. Its diagnostics say
> so: `afkd: could not give back the unrun claim on <key>; holding the claim for the next
> poll` on the first strike, and `afkd: could not give back the unrun claim on <claim>,
> its second undelivered verdict; leaving the claim in place for a human` on the second.
> The consequences below are unchanged: a permanently dead board delivers nothing between
> the two strikes, so it still costs one card five beats and, at worst, one extra agent
> run.

Consequences: while a lifecycle is owed the claim marker stays, so no second worker takes
a card whose terminal state has not landed — deliberate, and bounded at five beats. A
permanently-dead board therefore costs one card five beats plus, at worst, one extra agent
run, and ends loudly rather than silently. Per [ADR-0069](0069-no-backward-compat-before-1.0.md)
nothing migrates: `PENDING_FINISH_TRIES` and `PENDING_MAX` are constants, like
`CLAIM_LIFETIME`, and there is no new config surface.
