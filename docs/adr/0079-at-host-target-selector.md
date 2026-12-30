# ADR-0079 — `@host[:port]`: the daemon to aim at is an argument of the invocation

Status: accepted. 2026-09-04. The address of the daemon a command talks to moves out of
`afkd top`'s positional slot and onto a **target selector**, `@host[:port]`, accepted
anywhere in the argv. `afkd @orion top` and `afkd top @orion` are the same invocation;
`afkd top orion` is retired outright ([ADR-0069](0069-no-backward-compat-before-1.0.md))
and refuses with a line naming the new spelling. This supersedes
[ADR-0060](0060-client-server-split-and-afkd-top.md) §7's positional endpoint.

## 1. Context — one command's argument grammar owns a property of the invocation

`afkd top` is the only command that can aim at another machine, and it aims with the
argument slot every other command spends on a config `PATH`: `Route::Top { endpoint }` is
filled from the single positional the classifier collects, and `with_default_port`
normalizes it, so `afkd top orion` dials `orion:8788`.

It works, and it does not generalize. The target lives *inside one command's* grammar, so
every further daemon-facing verb — the one-shot control verbs, a remote `afkd status` —
would have to invent a positional order of its own. Worse, it cannot: `afkd stop
lunchbox::develop orion` is ambiguous against the `PATH` slot the implicit run owns under
[ADR-0029](0029-implicit-run-default-command.md)'s first-bare-value rule, which is the one
rule the whole CLI grammar rests on.

Naming a daemon is a property of the **invocation**, not of `top`.

## 2. Decision — a sigil, decided before the first-bare-value rule

- **The grammar.** A bare value beginning with `@` is the invocation's target. Its value —
  the token with the sigil stripped — is exactly what `top`'s positional accepted: an IPv4
  or IPv6 address, a bracketed v6, or a DNS name. It is handed to `run_top` in the same
  `Option<String>` parameter, so `resolve_target` still normalizes it through
  `with_default_port` (a portless target gains `:8788`) and an explicit target still wins
  over a configured `top { endpoint }`. Nothing inside `afkd-app` changes.
- **Position-free, and why it can be.** The `@` branch is decided in the parser's value arm
  **ahead of** ADR-0029's first-bare-value classification, and it touches neither the
  first-value flag nor the `PATH` slot. So `afkd @orion top` still reads `top` as the
  command word, `afkd top @orion` still leaves the positional slot empty, and the rule
  ADR-0029 states is untouched: `@` can be neither a command word nor a bare `PATH`, which
  is the whole reason a sigil was chosen over a flag or a second positional.
- **No validation beyond non-empty.** A bare `@` names no host and is unrecognized input; a
  garbage host resolves through `with_default_port` and fails at connect with the existing
  `no afkd daemon reachable at …` line. The parser stays a pure classifier
  ([ADR-0003](0003-env-and-cli.md)).
- **One target per invocation.** A second `@…` is unrecognized input, refused by the
  **later** token, sigil included. A bare `@` does not occupy the slot, so `afkd @ @orion
  top` refuses with `@` alone — the one token that is actually wrong.
- **Only a daemon-facing command may consume it.** At first that was `top` alone; §2a adds
  the five control verbs, §2b `status`, §2c `reload`, §2d `runs`, §2e `queue`, §2f
  `doctor` and §2g `validate`. Anywhere else —
  `unpack-skills`, `trace`, and the implicit run — the selector is unrecognized input,
  refused by the `@…` token as typed. That refusal is decided before the `help`/`version`
  arms, so `afkd @orion` and `afkd @orion --help` refuse (exit 2) rather than running or
  printing help.
- **`top`'s positional is retired, not aliased.** `top` now takes no positional and joins
  `status`/`unpack-skills` in the surplus-refusal block, with one asymmetry: its refusal
  carries a hint. Nothing has shipped, so ADR-0069 applies and there is nothing to keep
  working — but the one invocation that *used* to work earns a refusal that names the new
  spelling rather than dying as a generic surplus:

  ```text
  afkd: refusing unrecognized input: orion
    → name the daemon with a target: afkd @orion top
  ```

  The shape is [ADR-0074](0074-cli-diagnostic-prose-conventions.md)'s — the body states the
  fault, the `→` states what to type — reused rather than re-decided. `Route::Unrecognized`
  carries the hint so all diagnostic prose stays in `render`, and the hint is an owned
  `String` because it names the operator's own word.
- **The follow-up verbs amend this record.** A daemon-facing verb set (`start`/`stop`/
  `restart`/`fire`/`force`, §2a), a remote `afkd status` (§2b), `reload` (§2c), `runs` (§2d),
  `queue` (§2e), a remote `afkd doctor` (§2f) and a remote `afkd validate` (§2g) were
  separate changes; each
  extends the set of commands that may consume the target by amending §2 here, rather than
  opening a record of its own. An amendment may also settle that a verb **never** joins:
  §2j does exactly that for the five host-local verbs, and gives their refusal its `→`
  line.

## 2a. Amendment — the control verbs (2026-09-04)

The first of the follow-ups §2's last bullet reserves. `start`, `stop`, `restart`, `fire`
and `force` become command words, each taking **exactly one** required positional — the
service, qualified as the daemon knows it — and each consuming the invocation's target.
They send the operator commands the wire has always carried
([ADR-0026](0026-service-control-seam.md)'s `ServiceControl` subset,
[ADR-0060](0060-client-server-split-and-afkd-top.md) §2's `proto::Command`), for which the
dashboard's keymap was until now the only client.

- **`fire`, not `trigger`.** *Fire* is the glossary's canonical name for one activation, and
  already the wire's own label. *Renamed `run`, with `force` folded into `stop --abandon`, by
  [ADR-0083](0083-config-language-v2.md) (§1.4).*
- **`reload` is excluded** — *no longer true; see [§2c](#2c-amendment--reload-the-sixth-verb-2026-09-05), which is the change this bullet asked for. Kept as the record of why it waited.* The wire carries it, but its outcome is a prose
  `Meta::Reloaded { message }` with no machine-readable status: a build fault and a clean
  apply are both "a message". A verb that exits 0 on a config that failed to build is worse
  than no verb, so it needs an honest bit on the wire first — its own change. `SIGHUP` stays
  the scripted reload.
- **No wire change.** No new `Frame`, no new `Meta`, no `PROTO_VERSION` bump.

**The outcome contract.** The daemon never acks *success* — it sends `Meta::ControlNoOp`
only for a command it resolved as doing nothing — so each verb settles on its own edge in
the ordinary event stream: `ServiceArmed` for `start`/`restart` (emitted only **after**
`init` succeeds, and never when it faults, so the CLI inherits the honesty of the
dashboard's `[s]`), `ServicePaused { paused: true }` for `stop`,
a fire edge for `fire`, a poisoned `ServiceCrashed` for `force`. Exit 0 on the settle, 1 on
an `init` fault or a decline.

A `NoOp` is read against the **attach snapshot's** state, not off the frame: the supervisor
answers a stop it declines with `service_paused(true)` *and* a `NoOp` on two different
seams, so reading whichever arrived first would be non-deterministic. If the snapshot state
already satisfies the request the line reads `already stopped` / `already running` and the
exit is **0** — repeated invocations are idempotent, as in any service manager. Otherwise
the daemon declined, and the line says so with the state in it, exit **1**. The snapshot's
poison bit splits the two cases the daemon really treats differently: a force-abandoned
service is `already stopped (force-abandoned)` for a stop (exit 0) and a refusal for a
start/restart (exit 1).

The same snapshot is what makes a **mistyped name** an error: it is checked before anything
is written, because the supervisor answers a control naming an unknown service with a plain
`NoOp`, which on the wire is indistinguishable from "already stopped".

> **Amendment (2026-09-06) — one positional, one *family*.** Under
> [ADR-0047 #8](0047-service-instances.md) the required positional addresses the service
> **and every live copy of it**: `afkd stop bosse` reaches `bosse, bosse+1 …`, while
> `afkd stop bosse+2` reaches that copy alone. The fan-out is **client-side**, off the
> same attach snapshot the rules above already read — one ordinary command frame per
> copy, so "no wire change" still holds and the daemon is untouched. The outcome contract
> is unchanged and applies per copy: one line each, printed in family order, with exit 1
> if any of them is a failure. An operand that is neither a service nor a base any live
> copy hangs off keeps the mistyped-name refusal above, verbatim. `afkd top` is
> deliberately **not** included: each copy is already its own row with its own keys.

> **Amendment (2026-12-02) — the daemon resolves the family; no snapshot is read.** The
> attach snapshot is one wire line capped at `MAX_LINE`, so a daemon with enough services
> sent a snapshot no verb could read and every verb failed before its command went out.
> The paragraphs above (the `NoOp` read against the snapshot's state, the snapshot catching
> a mistyped name, the client-side fan-out "so the daemon is untouched") describe the
> first design and **no longer hold for the CLI**:
>
> - A one-shot client says so in its `Hello` (`oneshot: true`, omitted from the wire when
>   false). The daemon sends it the `Welcome` and live frames only — no snapshot, host-load
>   seed or backfill. A dashboard connection is unchanged.
> - On a one-shot connection the daemon resolves `start`/`stop`/`restart`/`run`/`abandon`
>   itself, with `instance_family` over its registry, and answers the asker with
>   `Meta::UnknownService { service }` (the mistyped-name refusal) or
>   `Meta::ControlTaken { service, copies }`. Each `ControlCopy` carries the copy's name,
>   state, poison bit, orphan bit and `already` — whether it was already in the asked state
>   (`ControlVerb::already_in`). The answer is queued before any frame the dispatch causes,
>   so the client builds its per-copy report from it and not from a snapshot, and the
>   `already stopped` / `already running` reading above is the daemon's, taken in one lock.
> - The daemon then dispatches each copy as the client did, one `daemon.control` line per
>   copy; the client still settles each copy on its own edge in the event stream. The
>   outcome contract, the two waits and the exit codes are unchanged.
>
> This adds wire surface (`Hello.oneshot`, `Meta::UnknownService`, `Meta::ControlTaken`),
> all additive, so `PROTO_VERSION` stays `1` and "no wire change" above no longer reads as
> true. `afkd top` still reads the snapshot, now without the cap.

**Two waits, keyed on an admission matrix.** *Accept* (5s) bounds the first frame about the
service; *settle* (30s) bounds the terminal edge, matching the daemon's own
`CONTROL_ACK_WAIT`. The accept wait applies only where the supervisor's dispatch arm
**must** answer promptly. Three cells do not: a `stop` joining an in-flight stop, a `restart`
joining an in-flight drain, and a `fire` at a service already working all take arms that
emit nothing until a drain (or the run in flight) ends. Those skip the accept wait and count
as accepted, so the report is the honest in-flight line at exit **0** — the daemon took the
command and is working — rather than a false "did not answer". The matrix is derived from
the dispatch arms and pinned by a supervisor test, so an edit that moves an emit reddens
there rather than turning a verb's report into a lie.

The tradeoff that buys: a `start` whose `init` outruns the settle wait exits 0 saying
`starting - init has not finished`, so `afkd start x && curl …` proceeds while `init` runs.
Exit 1 was rejected because the daemon demonstrably accepted and armed it, and because it
would contradict the same rule for a stop that outlives its drain; the line says plainly
what happened, and a script needing the stronger guarantee greps for `armed`.

**One daemon-side change.** `host::awaited_service` widens from the three edge-minting verbs
to **every** operator verb, so a `fire` at a stopped service and a `force` at a healthy one
get an ack watch and hear the daemon's decline at once instead of sitting out the accept
wait. The cross-verb revert this opens on the dashboard — a late `ControlNoOp` reverting
whichever optimistic edge is pending — is accepted rather than gated: the three edge-minting
verbs already race it, a verb on the frame would not disambiguate two invocations of the
same verb (only a per-command id would, and that is a wire change), and the flicker is
transient, healed by the other command's own settle edge. A model test pins the healing so
the claim is tested rather than asserted.

**Consequence.** Five more reserved words leave the implicit run's path-name space: a config
file named `stop` is now spelled `./stop`, ADR-0029's existing escape hatch. Pre-1.0, so no
alias and no compat shim ([ADR-0069](0069-no-backward-compat-before-1.0.md)).

## 2b. Amendment — the served status document (2026-09-04)

The second of the follow-ups §2's last bullet reserves. `status` becomes a target-consuming
command: `afkd @orion status` prints the same report a local `afkd status` prints, read off
`orion:8788` over the control wire. It keeps its "no positional" grammar (the snapshot is
per-home, not per-config), and the same `resolve_target` precedence every daemon-facing verb
takes — so a configured `top { endpoint }` sends a bare `afkd status` to that daemon, and an
explicit `@host` wins over it. Recorded here and in `docs/cli.md` rather than special-cased:
one rule for every daemon-facing verb is the point of the rule.

**Why the daemon serves its own document rather than the client deriving one from the card
snapshot.** The obvious shortcut does not work. `Meta::Snapshot` carries what a *dashboard
card* needs — name, state, group, trigger label/detail, `busy_ms`, `next_ms`,
`last_activity_ms`, the orphan/stale/poisoned flags — and **none** of what a status line
prints: `fires`, `failures`, `cost`, `tokens`, the last fire's outcome and age, the
breadcrumb. Those live only in the daemon's own `StatusHandle` model, written to
`status.json` and until now read by nobody else. Deriving a remote report from the card
snapshot would mean a second, thinner `status` output for remote daemons — two reports, one
command; widening `ServiceState` with counters no card renders is the same mistake from the
other side. So the daemon serves the document it already keeps, and **one renderer**
(`render_status`) prints it on both transports, with a parity test over one shared document
asserting the service lines cannot drift.

**Why the daemon's clock rides with it.** The document is entirely absolute epoch stamps, and
a client must never subtract its own wall clock from another host's. So the answer carries
`now_ms`, the daemon's clock at send time, and the client passes it straight through as the
renderer's `now`: every relative age ("up 2h14m", "last ok 8s ago") is computed inside the
answering daemon's clock domain. That is the skew-free posture `Meta::Snapshot { uptime_ms }`
and `ServiceState::next_ms` already take, applied to a wall-clock document.

**One additive wire pair, no version bump.** Inbound `Command::Status`, outbound
`Meta::Status { json, now_ms }` — additive growth, so `PROTO_VERSION` stays `1`
([ADR-0060](0060-client-server-split-and-afkd-top.md) §3's skew rule). An **older** daemon
decodes the query to `Command::Unknown` and ignores it, and the client times out honestly
after 5s with `the daemon at <addr> did not answer` — the same line a silent daemon earns.
The query is a read-only question, not a `ServiceControl` and not an operator verb: it is
intercepted by the connection mux exactly where `reload` is, answered on the asking client's
own queue rather than broadcast, and deliberately kept out of the control audit (the attach
that carried it is already on the transcript, [ADR-0065](0065-daemon-log.md)).

- **A draining daemon answers it.** The mux's drain guard refuses every *mutating* command,
  because forwarding one into a draining loop would silently drop it. A read-only query has
  nothing to drop, and "what is it doing?" is exactly the question asked of a daemon that is
  winding down — the report's own `state` column shows the drain. So the query is placed
  ahead of the guard.
- **Liveness for a remote report is "the daemon answered."** Never a pid check on a
  filesystem the client cannot see: the run lock is not served, and the report's `running`
  comes from the document's own `pid`. Exit 0 when the daemon answered, 1 when it could not
  be reached — the same gate a local `afkd status` gives a script, aimed at another host.
- **The frame cap is a refusal, not a truncation.** The codec bounds a line at 64 KiB. A
  compact document runs a few hundred bytes per service, so the cap bites only past ~150
  services; when it would, the daemon answers `Meta::Error` naming the document's size rather
  than writing a line the client cannot decode. A daemon holding no status handle at all (its
  home path did not resolve) answers `Meta::Error` too, and the client exits 1 printing it.
- **The document keeps two spellings.** `status.json` stays pretty — those are operator-`cat`ed
  diagnostic files — and the wire form is the same value rendered compact. One `to_value`,
  two renderings, so the transports cannot describe a daemon differently.

**Non-goals, restated.** No `--json` status: the document crosses the wire as JSON, but the
command still prints the human report on both transports; a machine-readable `afkd status` is
its own change. The dashboard is untouched — the card snapshot stays the TUI's seed. No remote
`trace` or log tailing.

## 2c. Amendment — `reload`, the sixth verb (2026-09-05)

The change §2a's exclusion bullet asked for. `reload` becomes a command word, joining the
five — with the asymmetry that it takes **no** positional. The wire's `Command::Reload` is
global (it names no service, and the daemon mints every recipe from the config it re-reads
itself), so the verb refuses a positional the way `status` does rather than requiring one
the way the five do. It consumes the invocation's target through the same block, so
`afkd reload` and `afkd @orion reload` both work.

**The honest bit, at last.** `Meta::Reloaded` gains
`outcome: ReloadOutcome` — `Applied` / `Failed` / `Unknown` — beside its `message`. Three
values rather than a bool, because a bool cannot be honest in **both** skew directions:
`#[serde(default)]` on a `bool` yields `false`, so an *older* daemon's clean reload would
print "your config is broken", the same lie inverted. `Unknown` is the `#[serde(other)]`
default, and the client reports it as *the daemon did not report a reload outcome* at
exit 1 — §2b's "the client times out honestly" posture, applied to a missing field. The
field is always spelled on the wire (no `skip_serializing_if`), which is what keeps
`#[serde(default)]` purely additive: `PROTO_VERSION` stays `1`
([ADR-0060](0060-client-server-split-and-afkd-top.md) §3), and a client built before this
still folds the frame and flashes its message.

Two wire values, not three: `Err(err)` (the config did not build) and
`Ok(ReloadBuild::Refused(why))` (a confiner refusal) differ only in *why* it is not live,
which the `message` already says, and a third variant with no consumer is vocabulary for
its own sake. The additive rule lets a later change split it without a version bump.

The **no-change fast path is `Applied`**. Nothing was swapped, but the operator asked whether
the config on disk is what the daemon runs, and on that path it demonstrably is — that is
exactly the condition the arm tests. It exits 0 and still reads `Config reloaded (no changes)`.

**The outcome contract, and why it needs no settle matrix.** Unlike the five, `reload` has
no service whose state moves: the daemon builds, reconciles and broadcasts one
`Meta::Reloaded` when it is done, and that frame *is* the verdict. The client reads past the
attach burst the way §2b's status client does, prints the message — verbatim, so a script
reads the same sentence the dashboard footer flashes, asserted by a parity test over one
shared frame — and exits 0 on `Applied`, 1 otherwise. A daemon that never answers within 30s,
or a draining one (the mux refuses `reload` while quitting, exactly as it refuses the five),
exits 1 with the reason. (2026-10-07: superseded by [ADR-0026](0026-service-control-seam.md)'s
2026-10-07 amendment — the daemon serves or refuses each of the five per service, by its band
of the quit, answering a refusal with `Meta::ControlRefused`; only `reload` is refused
outright.) The wait is 30s rather than §2b's 5s because it bounds the daemon's
own **work** — a rebuild plus a reconcile — not its liveness.

**The broadcast race is accepted, not closed.** `Meta::Reloaded` goes to every attached
client, so a one-shot `afkd reload` can in principle read another client's verdict. Three
reasons to accept it: the reload request channel coalesces, so two near-simultaneous asks
often produce one reload whose verdict is true for both; both reloads read the same config
file anyway, so the frame is a true statement about the file that was asked about; and
closing it needs a per-command id on the wire, which §2a rejected for `ControlNoOp` on the
same grounds. The residual loss is an operator editing the config between two reloads inside
one round trip.

**Consequence.** A sixth reserved word leaves the implicit run's path-name space: a config
file named `reload` is spelled `./reload`. `SIGHUP` is untouched and still hot-reloads — it
is just no longer the only scripted reload, and it never could be a checkable one, since
`kill -HUP` returns the instant the signal is delivered. What a reload *does*
([ADR-0028](0028-cold-reload.md)'s reconcile semantics, staleness, orphans, the `bind`
restart notice) is unchanged.

## 2d. Amendment — the served run listing (2026-09-05)

`runs` becomes the fourth target-consuming command and the seventh reserved word:
`afkd [@host[:port]] runs [SERVICE]` lists which runs are on a daemon's disk and how each
went. It takes **one optional positional** — a service to narrow to — so its grammar is
`trace`'s, not `status`'s, and it consumes the invocation's target through the same block, so
`afkd @orion runs` and `afkd runs @orion` are one invocation.

**Why a listing at all.** Nothing named a run. `afkd trace` has to be told which one, and
`afkd status` carries per-service counters with no run identity, so the only way to learn a run
id was to `ls` the daemon's `runs/` — which works on the daemon's own host and nowhere else.
The run corpus is the durable record ([ADR-0068](0068-run-trace-seam-and-run-tree.md)) and the readers to
walk it already existed: `recent_run_dirs` + `is_fire_run_dir` + `run_verdict`, the three the
tree backfill, the boot activity seed and the info view's run counters share. The listing
composes **those**, so `runs`, `trace` and the dashboard cannot disagree about what a run is.

**A document, not a burst.** §2b's status query serves one framed JSON line; the run-tree
backfill serves a burst of `Frame::Backfill` lines, because a `trace.jsonl` does not fit a
frame. A listing bounded at 20 runs per service does fit one, so it takes §2b's shape:
`Command::Runs { service }` → `Meta::Runs { json, now_ms }`, additive, `PROTO_VERSION` stays
`1` ([ADR-0060](0060-client-server-split-and-afkd-top.md) §3), an older daemon decodes the query
to `Command::Unknown` and the client times out honestly. Over the cap the daemon answers
`Meta::Error` naming the document's size rather than writing a line the client cannot decode —
§2b's refusal, not a silent truncation, which would make the two transports describe one corpus
differently. The daemon's clock rides with the answer for §2b's reason: every stamp in the
document is absolute, and a client may never subtract its own wall clock from another host's.

The query is read-only, so it takes the status query's posture exactly: answered on the asking
client's own queue rather than broadcast, placed **ahead** of the drain guard (there is nothing
to drop, and "what has it run?" is a fair question of a daemon that is winding down), and kept
out of the control audit ([ADR-0065](0065-daemon-log.md) — the attach that carried it is already
on the transcript). One renderer prints the table on both transports; the endpoint buys exactly
one extra header line.

- **The `SERVICE` column is the on-disk segment**, not the `ns::name` the mockup showed.
  Forced, not chosen: `name_segment` is documented as deliberately **not** reversible
  (a namespaced `a::b` and a flat service literally named `a__b` collapse onto one directory),
  so decoding would invent a name. It costs nothing — the encoding is idempotent, so the printed
  `<service>/<run>` pair is an `afkd trace` argument as-is — and it is the only spelling that can
  name an `instances auto` pool copy ([ADR-0047](0047-service-instances.md)), which no config
  lists. The *input* side still takes the name as the operator knows it. The alternative, naming
  the column off the daemon's live registry, is available to the remote arm and not to the local
  one, which would make the two transports print different names for one run.
- **Neither column is ever elided.** A shortened run id is not an argument `trace` accepts, and
  the pair those two columns spell is the whole point of the table.
- **A fire-bearing run with no verdict still lists**, reading `-` / `unfinished`. No end
  record means a run in flight or a daemon that went away mid-fire — exactly the run an operator
  most wants to `trace`. The filter is `is_fire_run_dir`, the dashboard's `Last Activity`
  filter; it is not `run_verdict`.
- **Nothing to list is a reason, never an empty table.** No anchor, no `runs/` base, an unknown
  service, a service whose dirs recorded only lifecycle passes, an empty corpus, and an
  unreachable daemon are six one-line diagnostics on stderr at exit 1. A header with no rows
  under it says none of them.
- **Both arms read the daemon's *default* `<state dir>/runs`**, ignoring a `runs_dir`
  relocation — the degradation the backfill and the served run tree already take, and the one
  `trace` takes by loading no config. A relocated daemon answers the "no run corpus at …" reason
  rather than a half-truth.

**Non-goals, restated.** §2b's "no remote `trace` or log tailing" is **untouched**: `runs` names
another host's runs, it does not serve them. No pruning or deletion (`afkd::prune_runs` is a
service, not a verb), no `--json` listing, and nothing on the wire a run dir does not already
record. A seventh reserved word leaves the implicit run's path-name space, so a config file
named `runs` is spelled `./runs` — [ADR-0029](0029-implicit-run-default-command.md)'s hatch, one more entry
in the same list.

## 2e. Amendment — `queue`, the seventh verb (2026-09-05)

`queue` becomes the fifth target-consuming command and the eighth reserved word:
`afkd [@host[:port]] queue [NAME] [WIDTH]` reads and sets how many fires a queue lane admits
at once — the scripted twin of the dashboard's `+`/`-`. Three forms in one word: **no lane**
lists every
lane the daemon's services name with its current width, **a lane** prints that width as the
bare number, and **a lane and a width** sets it. It consumes the invocation's target through
the same block, so `afkd @orion queue heavy 3` and `afkd queue heavy 3 @orion` are one
invocation.

**Why a verb at all.** A lane could be moved two ways: open a full-screen TUI over ssh and
press a key, or edit the config and reload — the permanent instrument for a temporary
decision, and one that re-reconciles every service the file touches
([ADR-0028](0028-cold-reload.md)). Neither is a line in a deploy script. The wire command
already exists, so this adds **no wire surface and no engine change of its own**: it is a
second client for `Command::QueueParallelism` / `Meta::QueueParallelism`, both of which
shipped with the dashboard's keys, so `PROTO_VERSION` stays `1` (ADR-0060 §3).

- **Absolute, never a delta.** The wire carries a target width, so two callers in the same
  second converge instead of stacking. A script that wants "one more" reads first and sets
  the number it computed; that read-modify-write races exactly as the dashboard's `+` does,
  and is answered the same way — the daemon broadcasts the effective width, so the next read
  is the truth. A delta word here would put the race back in the one client with no screen to
  notice it on.
- **The reads send no frame.** `attach` already hands back the snapshot, and every
  `ServiceState` on it carries its lane and that lane's **live** width (the daemon stamps it
  off the registry, never off the config). So both read forms fold the snapshot in hand: they
  report the runtime number, they cost one round trip, and — because they never reach the
  inbound-command match — they still answer while the daemon is draining, which is how "the
  refusal moved no lane" is checked rather than inferred.
  *(Amended 2026-12-02: no longer true. The snapshot is capped at `MAX_LINE` and a large
  daemon's overruns it, so the reads send one frame, `Command::Lanes`, over a one-shot
  connection (§2a's amendment) and read the table off the answer, `Meta::Lanes` built from
  the registry's live widths — still the runtime number, still one round trip. The command
  is answered to the asker alone and, like any query, while the daemon drains; a daemon with
  no lane registry answers `Meta::Error` and the read reports that. The set first reads the
  table on the same connection to canonicalize the operand, then sends the set.)*
- **A lane declared but named by no service is invisible to the reads and reachable by the
  set.** The snapshot is per service, while the registry mints a slot for every declared lane
  at boot. The asymmetry is deliberate: the reads report the lanes work is actually queued on.
- **`0` is silence, not a width.** `queue_parallelism` is `#[serde(default)]` and a slot
  floors at 1, so a `0` means the daemon stamped none — wire skew, or a husk card that learned
  its lane from a live `Queued` event. Printing it would hand a script a width no lane can
  hold, so a read that folds to `0` is a one-line reason at exit 1. A listing refuses as a
  whole rather than dropping a lane from a table that promises every lane.
- **The `1..=MAX_QUEUE_PARALLELISM` refusal is local, and is a usage error (exit 2).** Not a
  duplicated validation: the daemon *clamps*, and a clamp silently gives the operator a width
  they did not ask for, so `afkd queue heavy 99` must say so rather than quietly do 32. It is
  refused **before** anything dials, and the bound is rendered from the constant.
- **The wait is `statusclient`'s 5s**, not `reload`'s 30s: this bounds a mutex write and a
  broadcast, not a rebuild. It doubles as the skew path — a daemon predating the wire command
  decodes it to `Command::Unknown` and ignores it, which is indistinguishable from one that is
  simply not answering, so the timeout line claims nothing about the lane.
- **The answer is broadcast, so the client matches on the lane.** `Meta::QueueParallelism`
  goes to every attached client; a frame naming a different lane is read past. A concurrent
  change to the *same* lane by another operator is read as this one's answer — §2a's
  coalescing, accepted on the same grounds.
- **The lane is spelled as the daemon spells it.** The operand is matched byte-exact against
  the resolved canonical name the snapshot carries; this client resolves no namespace, exactly
  as the five service verbs take a service name as the daemon knows it.

**The first two-positional command**, which narrows [ADR-0029](0029-implicit-run-default-command.md)'s
routing rule 3. The second value is not a `PATH` and its slot is only ever fillable once
`queue`'s own command word has been read, so every other command's surplus refusal is
unchanged; a third value to `queue` is that same surplus refusal. An eighth reserved word
leaves the implicit run's path-name space, so a config file named `queue` is spelled
`./queue` — ADR-0029's hatch, one more entry in the same list.

**Non-goals.** No delta form, no config write (the change lives in the daemon's memory and any
reload puts the declared width back), no occupancy (how many fires hold the lane and how many
wait stays off the wire, as the dashboard decided), no queue creation (naming a lane the
daemon does not have is a refusal, never a new lane), and no `--json` — when the CLI grows a
machine format it grows it once. The config-body twin, `afkd_queue NAME { parallelism n }`,
is a third surface that shares the daemon-side write and no client code.

## 2f. Amendment — the served readiness pass (2026-09-06)

`doctor` becomes the sixth target-consuming command: `afkd @orion doctor` runs the readiness
pass **on orion, against the config orion's daemon loaded**, and prints it through the very
renderer a local `doctor` uses, under the very same `0` / `3` gate. `afkd status` reports what
a daemon *is* doing; nothing reported whether the host still *can* — a vendor CLI uninstalled
by a package upgrade, a `git` that moved, a confiner that disappeared — and until now the only
way to ask was a shell on the box.

**The one asymmetry in the target-consuming set: `doctor` keeps a local positional.** It is
the only one of the six that names a file, so the grammar is conditional. With **no** target
the `[PATH]` is `validate`'s, unchanged. With one, the positional is a **usage refusal** (exit
2) carrying §2's `→` hint shape:

```text
afkd: refusing unrecognized input: some.conf
  → a remote doctor answers for the daemon's own config: afkd @orion doctor
```

The client cannot read a file on the remote host, so naming one would be the promise `reload`
refuses to make for the same reason. Serving an *arbitrary* config is a non-goal: it would put
the daemon in a "read any file for any client" posture remote `trace` also refuses.

**And the one divergence from the `top { endpoint }` rule.** `status`/`top`/`runs`/`queue` let
a configured client endpoint redirect a bare invocation — one rule for every daemon-facing
verb. `doctor` does **not**: only an explicit `@host` goes remote. Because it is the command
that also names a local file, inheriting that default would make `afkd doctor ./my.conf`
silently probe another machine against a config it never read. The stored `top { password }`
is still read, for a gated endpoint. Stated here and in `docs/cli.md` rather than left to be
discovered.

**One additive wire pair, no version bump.** Inbound `Command::Doctor` (a unit variant —
carrying no field is what makes it impossible for a client to widen the daemon's work),
outbound `Meta::Doctor { json }`. `PROTO_VERSION` stays `1` (ADR-0060 §3's skew rule); an older
daemon decodes the query to `Command::Unknown` and the client times out honestly. The query is
read-only in the sense that matters to the mux — it mutates no daemon state — so it takes
§2b's posture exactly: answered on the asking client's own queue, placed **ahead** of the drain
guard ("can this host still run it?" is a fair question of a daemon winding down), and kept out
of the control audit, since the attach that carried it is already on the transcript
([ADR-0065](0065-daemon-log.md)).

**No `now_ms`, unlike its two siblings.** That field exists on `Meta::Status`/`Meta::Runs` so
absolute stamps land in the daemon's clock domain. A readiness report is entirely
present-tense — a verdict about the host as it is right now — and carries no stamp at all, so
the field would be one nothing reads. The report crosses as a serde **mirror** in `afkd-app`
(`doctorclient`), not as `ReadinessReport` itself: that type lives in `afkd-system`, which
carries no serde, and the tree's direction is to keep it that way (`proto::NodeStatus` mirrors
the engine's for the same reason). An outcome tag this build has no name for decodes to
*indeterminate*, which **fails** the gate ([ADR-0014](0014-doctor-host-readiness.md) §6) —
fail-closed, so a newer daemon's verdict can never read as "ready".

**This is the one served query that executes**, and both of its costs are settled rather than
guessed:

- **Bounded, not cached.** The daemon runs the pass on demand, at most **one at a time**, under
  a `DOCTOR_DEADLINE` (20s, under the client's own 30s wait so a slow daemon reads as "I could
  not finish", never as silence). A query arriving while a pass is in flight is refused with
  `Meta::Error` rather than queued. A cache was rejected: a cached verdict answers a question
  about the *past*, and the motivating cases — a CLI uninstalled an hour ago, a credential that
  expired — are exactly the ones a stale answer gets wrong. Nothing a client sends changes how
  much work the daemon does: the query has no fields, each probe is already bounded by
  `PROBE_TIMEOUT`, and the pass's size is a function of the daemon's own config. The
  single-flight guard is cleared by an RAII drop on the pass's own thread, so a probe that
  panics or wedges keeps refusing concurrent queries (correct) without wedging the daemon into
  refusing forever.
- **Refused on an unauthenticated endpoint.** Every other served query is a file or memory
  read; this one forks. So it is answered on a UDS connection (the local trust boundary) and on
  a password-gated TCP one, and **refused** on `Auth::Open` — a TCP endpoint whose `bind` opted
  out with the bare-word `password none` (§6 amendment). An endpoint the operator declared
  public must not be able to make the daemon spawn processes on request. The gate is this
  query's alone: `status`, `runs` and `queue` are untouched on the same connection.

**The daemon re-reads its config file.** The pass runs `doctor(config_path)`, not a check
against the graph in memory, so it answers for the file as it stands *now* — which is what a
reload would load, and is the honest reading of "can this host run its config". The
consequence, accepted: a remote `doctor` can report a fault the running daemon is not yet
suffering from. A second, smaller one: the probe children live in a fresh `ChildProcessGroups`
unknown to `--managed`'s exit-time cgroup sweep, so a probe caught by a shutdown is reaped by
its own timeout rather than by the sweep — short-lived and bounded. (The sweep and
`--managed` went with ADR-0058's amendment of 2026-12-18; the probe's own timeout is what
reaps it still.)

**Exit codes are the local ones, plus one distinction.** Ready ⇒ 0, not ready ⇒ 3. A daemon
that was unreachable, refused the pass, or never answered ⇒ **1**, with the reason on stderr
and nothing on stdout: "could not ask" and "not ready" are different answers, and a script
routing on 3 must never see the first. The remote arm buys **no** header line — `status`'s
report starts with an `afkd@host:` line and a readiness report has no such slot — so the two
transports' stdout is byte-identical, pinned by an e2e that runs both against one config and
compares.

**Non-goals.** No probing an arbitrary remote config (above), no change to the probes
themselves or to a local `doctor`'s output, and no `--json` report — when the CLI grows a
machine format it grows it once. `doctor` was already a reserved word, so no path-name space is
lost.

## 2g. Amendment — the served config validation (2026-09-07)

`validate` becomes the seventh target-consuming command: `afkd @orion validate` re-reads **the
config on orion's disk** in the same collecting mode a local `validate` uses, and prints the
same aligned findings card and verdict, under the same `0` / `1` gate. **Nothing is applied** —
this is the dry run a reload is not. Until now, "is the config sitting on orion right now
actually loadable?" was unanswerable from anywhere: `reload` tells you only after the fact and
only by attempting it (it keeps last-good and narrates `Reload failed: … - previous config
still active`), and `SIGHUP` returns the instant the signal lands. An operator whose config is
deployed by configuration management, rather than typed over ssh, had no way to ask before
applying.

**The grammar is §2f's, one verb over.** `validate` and `doctor` are now the *pair* of
target-consuming commands that name a local file, so both take the conditional positional and
both share the hint, differing only in the verb it echoes back:

```text
afkd: refusing unrecognized input: some.conf
  → a remote validate answers for the daemon's own config: afkd @orion validate
```

The reason is the one §2f gives and one more: a served command that read a client-named path
would become a file reader for anyone who can open the port. A configured `top { endpoint }`
likewise does **not** redirect a bare `afkd validate` — with the pair complete this is no longer
a single command's exception but the rule for both file-naming commands, and its reason is
sharper here, since `afkd validate ./my.conf` is the invocation an operator types every day. The
stored `top { password }` is still read, for a gated endpoint.

**One additive wire pair, no version bump.** Inbound `Command::Validate` (a unit variant, for
§2f's reason), outbound `Meta::Validate { json }`. `PROTO_VERSION` stays `1` (ADR-0060 §3's skew
rule); an older daemon decodes the query to `Command::Unknown` and the client times out
honestly after the 5s its read-only siblings pay. The mux posture is §2b's exactly: answered on
the asking client's own queue, placed **ahead** of the drain guard ("would this config still
load?" is a fair question of a daemon winding down, and a dry run has nothing for that guard to
drop), and kept out of the control audit. No `now_ms`, for §2f's reason: a findings card is a
statement about a file's contents, not about a moment.

**The card crosses, not the error.** `ValidationReport` carries `Finding { file, error }` where
`ConfigError` is a large located enum in `afkd-config` — a crate that deliberately has no
serializer, and should not grow one for a wire concern (`proto::NodeStatus`' reason, one crate
down). It does not need one: the card is already flattened one step before rendering into a
private row of plain strings, composed **only** from the config core's own accessors
(`Finding::location`/`card_message`/`fix_note`, `ConfigWarning::location`/`card_body`/
`card_fix`) — which is exactly the "presentation layers only print those, they never re-phrase"
contract those accessors state. So that row *is* the wire form. It moves down into `afkd-app`
(`card.rs`) with the rest of the composition — the verdict subject, the counts, the
checked-files listing — while the CLI keeps the writing half (the column widths, the glyph
colours, the two sinks). Byte-identity between the transports is therefore **structural**:
there is one composer and one renderer, and the only thing between them is a lossless JSON
round-trip.

**Cost, stated: a re-parse per query, and that is all it needs.** The daemon re-reads its config
file on every ask, so the answer describes the file as it stands *now* — which is what a reload
would load. That is a bounded read of a small file with **no spawn and no network**, unlike
§2f's pass, so it needs no cache, no deadline, no single-flight guard — and **no auth gate**. It
belongs with `status`/`runs`, which are answered on an unauthenticated endpoint, rather than
with `doctor`, whose gate is about *forking* and not about disclosure; applying that gate here
would imply the wrong rule. The disclosure it does make on a `password none` endpoint — the
daemon's config paths and its fault text — is the class `status` already makes there (service
names, states, the config path in the status document), and is a decision rather than an
oversight. Two refusals bound the rest: a host with no injected config path (a non-daemon host,
including `validate`/`doctor`'s own in-process host), and a card over the codec's 64 KiB frame
limit — refused by size, never clipped, since a config whose faults alone outrun 64 KiB has more
urgent problems.

**A document this build cannot decode is not a verdict.** `runs` and `doctor` degrade a garbled
document to an empty listing/report, each of which renders as an honest "nothing here". An empty
*card* would render as `✓ : valid` — a false green about a config nobody read — so the decoder
returns an `Option` and a `None` becomes the same unanswered diagnostic an unreachable daemon
produces.

**Exit codes are the local ones, plus that distinction.** Clean ⇒ 0, any error ⇒ 1. A daemon
that was unreachable, refused the query, never answered, or served an unreadable card ⇒ **1**,
with the reason on stderr under an `afkd validate: ` prefix and **nothing** on stdout — so a
script can never read "could not ask" as "invalid". Pinned by an e2e that validates one config
over both transports, over a clean arm and an arm whose *included* fragment is broken after the
daemon booted, and compares their bytes.

**Non-goals.** No validating a config the client names (above), no applying anything (`reload`
is the apply), no change to a local `validate`'s output, and no `--json` card on either
transport — the document crosses as JSON, but both transports print the human card.

## 2h. Amendment — a lane's width is optional on the wire (2026-09-09)

`ServiceState::queue_parallelism` becomes an `Option<u32>`, `skip_serializing_if`-omitted when
absent. This **supersedes §2e's "`0` is silence, not a width" bullet**: absence is the silence,
and `0` is a width like any other — printed by `afkd queue`, painted by the `Queues` section,
suffixed by the info view's `Queue` row, and folded by the same `max` the two surfaces already
use (`Option`'s own `Ord` ranks `None` below every width, including `Some(0)`, so a husk still
loses to a real card without a special case).

The sentinel conflated three facts that arrive from a daemon the same way — this service is on
no lane, this lane has no live slot behind it, this daemon is too old to send widths at all —
with a fourth one nothing could yet produce: a lane whose width really is zero. Six readers keyed
on the `0` to tell the first three from a real number, which is sound only while no lane can hold
`0`. That is a property of the config layer, not of the wire, and the moment a queue can be
paused it stops holding — leaving the lane an operator had just paused painting `?`, the spelling
for "unknown", which is the one lane whose width they most need to read.

**The wire shape is what makes this additive.** `None` goes out as an **absent key** — byte for
byte what a daemon predating the field already sends — so a peer still decoding into a
`#[serde(default)] u32` reads `0` and lives. A serialized `null` would fail that decode and take
the whole `ServiceState` line with it, which is why `skip_serializing_if` is load-bearing rather
than tidiness. `PROTO_VERSION` therefore stands still (ADR-0060 §3).

**The local refusal band is `0..=MAX_QUEUE_PARALLELISM`**, and §2e's *reason* for it is
unchanged: the daemon clamps, and a clamp still hands back a width nobody asked for, so
`afkd queue heavy 33` is still a usage error (exit 2) before anything dials. The host's own clamp
loses its floor for the same reason — `0` is a width to pass through, and what a lane does with
one is the slot's business, not the wire's.

**Nothing about pausing lands here.** The config validator still faults on `parallelism 0` and
the engine's slot still floors at 1, so `0` remains unreachable from a config and every rendered
byte for every width a lane can currently hold is unchanged. `afkd queue heavy 0` therefore
dials and answers `heavy: parallelism 1` — the width the lane ended up at, which is what this
verb has always printed rather than the request echoed back. *No longer true as of the pause
change; `parallelism 0` is a declared pause and `afkd queue heavy 0` now answers
`heavy: parallelism 0`. Kept as the record of why the sentinel moved first.*

## 2i. Amendment — `@` is also a plugin scope (2026-09-17)

**A `@…` value holding a `/` is not the target.** ADR-0082 §9 gives a plugin a scoped name,
`@scope/leaf`, which is also the path it is placed at under the plugins root; ADR-0082 §10's
four verbs take that name as their positional. Under §2 as written, `afkd install
@testplugs/webui` never reached `install` at all — the token was claimed as the invocation's
target, `install` is not in §2's daemon-facing set, and the word was refused as unrecognized
input (exit 2). The two grammars collided at the first character.

**The discriminator is the `/`, not the command word.** A target can never hold one: §2 admits
an IPv4 address, a bracketed IPv6 address or a DNS name, and §4 already declares a UDS path
selector a non-goal. So the two grammars separate on the token alone, with no lookahead at what
command follows — which keeps the selector position-free and the parser a pure classifier
(ADR-0003). Making the arm depend on the verb was rejected: it would make `@…` classification
order-dependent, and it would need a second pass.

**Four shapes move, and none of them works today.** A `/`-bearing `@` word now falls through to
ADR-0029's ordinary first-bare-value classification:

| Invocation | Before | After |
|---|---|---|
| `afkd @a/b top` | selector misuse, unrecognized, exit 2 | config `PATH` `@a/b` + surplus `top` |
| `afkd @a/b install` | selector misuse, exit 2 | config `PATH` `@a/b` + surplus `install` |
| `afkd @a/b` | selector misuse, exit 2 | implicit run over a config file named `@a/b` |
| `afkd @/run/afkd/sock top` | accepted as target `/run/afkd/sock`, dies at the dial | config `PATH` + surplus `top` |

Row 2 is the one to say out loud: **a plugin name, unlike a target, is not position-free.**
`afkd @a/b install` does not reach `install`, because the name is an ordinary positional and
ADR-0029's first bare value wins. That is the price of the same mechanism row 1 buys, and
verb-then-name is the order `docs/cli.md` documents anyway. Row 4 is §4's own UDS path
selector — the one `/`-bearing `@` word this record names by hand, written here with the
socket's current leaf (ADR-0075 retired the one §4 spells). It stays a non-goal; it merely
earns a different, earlier fault than the dial it used to die at.

**§4's "`@` meaning anything but a daemon endpoint" is superseded for this single case**: a
`/`-bearing `@` word. The flat sigil is untouched — `@orion`, `@orion:9000` and `@[::1]:8788`
are targets exactly as before, and a flat `@…` at a verb that names no daemon is still
unrecognized input. §4's **UDS row is not superseded.**

## 2j. Amendment — the host-local verbs never join (2026-09-17)

**The first follow-up that settles a verb *out* of §2's set, permanently.** `install`,
`update` and `uninstall` (ADR-0082 §10), and `plugins` and `unpack-skills` before them, read
and write the plugins and skills trees of the machine they run on. Under §2 they refuse the
invocation's target, and they refuse it **mute** — a word rejected with no statement of the
rule, which reads like a gap rather than a decision. This amendment records that it is a
decision, and gives the refusal the `→` line §2 already minted for `top`'s retired
positional:

```text
afkd: refusing unrecognized input: @orion
  → install writes this host's own plugins root: run it on that host instead
```

`update` and `uninstall` take the same sentence with their own verb, `plugins` *lists* where
the others *write*, and `unpack-skills` names this host's own **skills tree**. Lowercase
throughout (ADR-0074 §2), and the leading word is the operator's own command word, which
that record keeps verbatim anyway.

Three findings settle the refusal, and each is a reason a later change should not reopen it:

- **A remote install cannot finish the job.** Placing a plugin on another host changes
  nothing there on its own. A running daemon never rescans (ADR-0082 §9); discovery happens
  at load and reload, and [ADR-0028](0028-cold-reload.md) is restart-to-adopt on top of
  that. All three plugin shapes are armed by *config* — a provider or worker by a service
  naming its kind, a companion by a `plugin NAME { … }` block, a conf pack by an `include`.
  §2f/§2g already refused to so much as *name* a remote config file ("naming one here would
  be a promise afkd cannot keep"); editing one is further still. The operator must reach
  that host to arm the plugin anyway, and once there `afkd install` is one more line.
- **`update` and `uninstall` would refuse themselves.** Both consult the config of record
  and refuse while a live config names a kind the plugin provides, or an `include` reaches
  into it. The one case with a story for a remote verb — "advance the plugin orion is
  already running" — is precisely the case their own rule rejects until the service is
  stopped and the config edited. On that host.
- **It would spend ADR-0082 §12's central security property.** The install path runs a
  stranger's code: a manifest's declared `build` line is executed with a ten-minute budget.
  A wire command carrying `install` would mean the daemon fetching a URL and compiling
  arbitrary code, for up to ten minutes, on behalf of whoever holds the TCP `password`
  ([ADR-0060](0060-client-server-split-and-afkd-top.md) §6) — turning a control channel
  that today only starts, stops, fires and reads into a remote code-execution channel.
  §12's promise is "the install path is never a silent code-execution channel", and its
  first bullet is "Installing is a verb the operator types". The wire has no shape for the
  reply either: an install's failure report is the build's whole captured output, the same
  burst that kept `trace` off one `Meta` line.

**`trace` and the bare run deliberately keep the mute refusal.** A remote `trace` is still
to come, so "run it on that host instead" would be a promise soon broken; and the bare `afkd @orion` is a different fault — no verb at all, which §2 already
decided refuses flat and which leaves nothing to state a rule about.

**Nothing else moves.** Same body, same offender list, same exit `2`. A second fault beside
the target keeps its place (`afkd @orion install --log-format=json` refuses
`--log-format @orion`), and `plugins`/`unpack-skills` still take a surplus positional with
it (`afkd @orion plugins extra` refuses both words) — the hint rides under whatever the list
turns out to be, because it is recorded where the target is *consumed*. No target consumed
⇒ no hint, which is what keeps §2i's `afkd @a/b install` — a `/`-bearing value, never a
selector — refusing exactly as that amendment left it.

## 2k. Amendment — no configured endpoint, no stored password (2026-11-08)

`afkd top` reads no file of its own (the 2026-11-08 amendment of
[ADR-0060](0060-client-server-split-and-afkd-top.md)), so the client `top { endpoint }` and
`top { password }` this record leans on are gone. Three rules change meaning, and their text
above stays as written:

- **§2's precedence and §2b's redirect.** There is no configured endpoint for a target to
  win over and none to redirect a bare invocation. With no `@host[:port]`, `top`, `status`,
  `runs`, `queue`, `reload` and the control verbs all talk to the local socket. A target is
  the only way to name another daemon.
- **§2f's divergence and §2g's rule.** `doctor` and `validate` go remote only on an explicit
  `@host`. That is no longer an exception to the `top { endpoint }` rule; it is the one rule
  every daemon-facing verb follows.
- **The stored password.** "The stored `top { password }` is still read" (§2f, §2g) has
  nothing left to read. Every verb dials a gated endpoint with no password, prompts once on
  the daemon's challenge and redials. A daemon call in afk code,
  `afkd.connect(endpoint, password=…)`, dials only with the password it writes and never
  prompts.

## 3. Consequences

- **ADR-0029's reserved-word-wins rule gains a sigil sibling.** Only a value that *starts*
  with `@` is the target, so a config file literally named `@thing` is spelled `./@thing` —
  the same escape hatch `./validate` already is, and stated as such in ADR-0029's routing
  rules.
- **`afkd top orion` stops working**, with a refusal that costs one line to act on. The
  blast radius is the repo's own fixtures and whatever sits in a shell history.
- **The help screen shows the target where it belongs**: a `USAGE` line, an `OPTIONS` row,
  and an example — not a bracket on `top`'s `COMMANDS` row, which now takes no positional.
- **`--` is not considered.** `afkd -- @orion top` still reads `@orion` as a target, since
  `lexopt` yields post-`--` arguments as values. afkd's grammar has never documented `--`;
  `./@thing` is the documented escape hatch, and a second one would earn nothing.

## 4. Non-goals

- **New verbs.** This record only moves where the address is typed.
- **`@` meaning anything but a daemon endpoint** — not a config namespace, not a service
  namespace, not a local state directory (that is `$AFKD_HOME`). *Superseded by §2i for the
  single case of a `@…` word holding a `/`, which is a plugin scope (ADR-0082 §9) and never
  an address.*
- **A UDS path selector** (`@/run/afkd.sock`). The local socket is the no-selector default,
  and a second spelling for it earns nothing.
- **Keeping `afkd top orion` working** (ADR-0069).
- **A remote install**, nor a remote `update` or `uninstall`, now or later. §2j records
  the refusal and the three findings behind it; it does not defer the feature.
