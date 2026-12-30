# ADR-0060 — Client/server split: replace `afkd -i` with `afkd top` over a control socket

Status: accepted, 2026-07-11; amended 2026-07-12, 2026-07-13, 2026-07-16,
2026-07-20 (§3/§5/§6: the `password none` opt-out), 2026-08-05 (§4: the socket leaf
is `afkd.sock`, superseding the socket half of the 2026-07-13 de-stutter), 2026-10-09
(§6: lang v2 spells the opt-out `password nil`), 2026-11-08 (§5/§6/§7: `afkd top`
reads no file of its own), and 2026-12-03 (the `afk` and `afkd` binaries);
**implemented**. This was a
**design-only** record at authoring — the ADR came first, the implementation later —
`afkd top` and its control socket ship. It designs the split of the interactive TUI
out of the supervisor process: a running afkd **hosts** a generic, client-agnostic
control/observation socket, and a separate **`afkd top`** client attaches to it (local
by default, remote over TCP when configured) to render the dashboard. `afkd -i` is
**removed** and replaced by `afkd top`. Spends the reservation both
[ADR-0058](0058-headless-run-and-daemon-hardening.md) and
[ADR-0059](0059-headless-observability-and-claim-reaper.md) recorded — "the
`Reporter`/`ServiceControl` seams are the natural RPC surface … the Tier-3
daemon/client split remains future work" — and
[ADR-0024](0024-interactive-tui-dashboard.md)'s **reserved** `afkd top` command word.

> **Amended 2026-07-12 by [ADR-0063](0063-log-lines-on-the-control-wire.md) — a third
> wire seam.** §2's "two seams … and nothing else" and §3's "Three `type`s" are widened
> to **three** engine seams (`Reporter` / `ServiceControl` / `LogSink`) behind **four**
> message `type`s (`event` / `command` / `log` / `meta`): ADR-0027's log-capture
> `LogSink` crosses the socket as a `log` frame so `afkd top` renders a live log pane.
> This is a boundary widening only — the transport, handshake, auth, and fan-out below
> are unchanged. See [ADR-0063](0063-log-lines-on-the-control-wire.md) for the log-seam
> design (live-only attach, best-effort under volume, disclosure posture).

> **Amended 2026-07-13 — the socket de-stutters.** The control socket drops its
> redundant `afkd.` prefix (`~/.afkd/sock`), in lockstep with the ADR-0059 per-home
> state files (`lock`/`status.json`/`claims.json`) — the `.afkd/` directory already says
> it. `sock` is simply the name (afkd has never shipped, so there is nothing to migrate
> from — [ADR-0069](0069-no-backward-compat-before-1.0.md)); `afkd top` resolves the
> socket through `socket_path()`, so no client change is needed. See the ADR-0059
> amendment for the new `exited_ms` exit stamp.
>
> *Superseded for the socket by the 2026-08-05 amendment below (the leaf is `afkd.sock`
> again); the ADR-0059 state files it named keep their de-stuttered names.*

> **Amended 2026-07-16 — reload no longer auto-applies to a running service; the
> `*` stale sigil is restored.** §2's "drain-and-re-arm" transition (above) and the
> "changed transitions flow out as ordinary events" note (open question, below) described
> a reload that **stopped and re-armed** a changed running service on its own. That
> reverses [ADR-0028](0028-cold-reload.md)'s cold-reload contract ("a reload never touches
> a running service; the operator adopts via `r`"). A reload now **stages** the new recipe
> onto the running service (a new `ServiceControl::Restage`, host-internal like `Insert` /
> `Start { recipe }`) and marks it **stale** — a durable per-service wire bit that lights
> the `*` sigil on `afkd top`, mirroring the `!` orphan bit. The running instance keeps its
> old recipe until the operator's `r`/restart re-arms onto the staged one, which clears the
> sigil. So no half of the reconcile starts work of its own: an *added* service is inserted
> parked (ADR-0028) and a *changed running* one is staged, never bounced — both waiting on
> the operator's `s`/`r`.

> **Amended 2026-07-20 — a TCP `bind` may opt out of its password with `password none`.**
> §6's "TCP **requires** it" gains one deliberate escape hatch, and §3's reserved auth
> challenge is implemented. The bare word `password none` inside `bind { … }` binds the
> endpoint **unauthenticated**; §5's welcome `auth` gains `"open"` for such a connection,
> distinct from the UDS `"none"`; the client no longer prompts for a password up front but
> **dials first** and prompts only on a `challenge`; and the handshake family gains a
> fieldless `Handshake::Unknown` catch-all so §3's skew rule covers it as it already covers
> the streaming family. The fail-closed default is untouched: a missing, empty, or
> interpolated `password` still disables TCP. See §3, §5, and §6 below.

> **Amended 2026-10-09 — lang v2 spells the opt-out `password nil`.** In the v2 `daemon`
> block, `password` is a `string?`, and only the literal `nil` written as the value binds
> the endpoint unauthenticated, with the same warning on every load. Whether a password
> is gated no longer hangs on a pair of quotes. Nothing computed opens the endpoint: a
> `nil` written into the value (`env.get("X") ?? nil`), or a password that is `nil` at
> load because a variable is unset, is a load error, so no environment variable can open
> it. `password none` and an empty password are load errors too, and `password "none"`
> is an ordinary literal password. The 2026-07-20 text above stays as the record of the
> v1 spelling.

> **Amended 2026-08-05 — the socket leaf becomes `afkd.sock`; this supersedes the socket
> half of the 2026-07-13 de-stutter above.** The control socket is `<home>/.afkd/afkd.sock`.
> This is a **reversal**, not a refinement: the 2026-07-13 amendment stays in place, dated,
> as the record of what was decided then, and its ADR-0059 state files (`lock`,
> `status.json`, `claims.json`) plus ADR-0065's `daemon.log`/`daemon.log.old` are
> **untouched** — only the socket moves back. The narrower rule that survives, which the
> tree already half-followed:
>
> - **A name read *outside* `.afkd/` keeps the `afkd.` stem.** `afkd.conf` already did
>   (ADR-0020 §2), because it is typed on the CLI. `afkd.sock` now does, because it is read
>   in `ss -lx` / `lsof` / `fuser`, in the no-daemon refusal (`no afkd daemon reachable at
>   …`), and in the `socket bound: path=…` daemon-log line — none of which give the reader
>   the containing directory as context. And `.sock` alone is a *type suffix*: it is family
>   1's marker (`docker.sock`, `mysqld.sock`) wearing family 2's clothes (a spelled-out
>   name in the daemon's own dir, `/run/systemd/notify`), belonging to neither.
> - **A pure state file keeps the de-stuttered name.** Exactly as ADR-0059/0065 left it.
>
> **The location does not move.** The path stays `afkd_home_dir()` + the leaf
> (`$AFKD_HOME` > `$HOME`, ADR-0020 §9), which covers both deployment modes with one rule
> and no code: `systemctl --user` gets `HOME` set to the invoking user's home, so daemon
> and client resolve the identical `/home/<user>/.afkd/afkd.sock`; the packaged system unit
> pins `Environment=HOME=/var/lib/afkd`, so it binds `/var/lib/afkd/.afkd/afkd.sock` at
> `0600`, reachable by the `afkd` user and by root.
>
> **`$XDG_RUNTIME_DIR` was considered and rejected.** It re-keys the socket by **uid**
> while everything else is keyed by **home** — ADR-0058's mutual exclusion is a `flock` on
> `<home>/lock`, so two daemons with different `$AFKD_HOME` under one uid are legal and
> would collide on a single `/run/user/N/afkd.sock` (the parallel e2e suite does exactly
> this). It does not exist under the packaged unit (`User=afkd`, no PAM session, hence no
> `$XDG_RUNTIME_DIR`), so afkd would carry a second placement rule plus a
> `RuntimeDirectory=`. And the standing rule is no XDG vocabulary
> ([ADR-0020](0020-afkd-home-and-bootstrap.md), [ADR-0017](0017-skill-resolution-and-linking.md)).
> **Known limitation:** a `$HOME` on NFS has no working unix-domain socket; the escape
> hatch is `$AFKD_HOME` pointed at local storage, not code.
>
> **No migration** ([ADR-0069](0069-no-backward-compat-before-1.0.md)): the new name simply
> *is* the name. A daemon already running across the binary swap keeps its old `sock` bound
> until it restarts, and that leftover file is inert litter nothing will ever clean up —
> one restart, no code. A leftover `afkd.sock` from a pre-2026-07-13 build is not a legacy
> file at all: it is the live path, and the host unlinks whatever sits there before binding.
>
> *Superseded in whole by the 2026-08-19 amendment below: the leaf is `sock` again, and the
> location moved to afkd's state directory.*

> **Amended 2026-08-19 by [ADR-0075](0075-xdg-base-directories.md) — the socket is
> `<state dir>/sock`; both the naming and the location paragraphs above are superseded.**
>
> **Naming.** The leaf de-stutters back to `sock`, and this time it stays. The 2026-08-05
> amendment justified the `afkd.` stem with "a name read *outside* `.afkd/` keeps the stem",
> because `ss -lx`, `lsof`, the no-daemon refusal and the `socket bound: path=` line gave
> the reader no containing directory as context. **That premise died with the dotfolder.**
> In every shape the XDG split produces, the containing directory is literally named `afkd`
> (or is afkd's own flat `$AFKD_HOME`), and all four of those readers show the **full path**,
> never the bare leaf. The narrower rule survives with exactly one member left: `afkd.conf`
> keeps its stem, because it is typed on the command line as an explicit `[PATH]` — the one
> case where the leaf really does travel without its directory.
>
> **Location.** `afkd_home_dir()` is gone. The socket lives in afkd's **state** directory
> (`$XDG_STATE_HOME/afkd`, default `~/.local/state/afkd`), beside the run lock, the status
> snapshot, the claim journal and the daemon log — the same family, resolved by the same
> anchor. `$AFKD_HOME`, now naming afkd's own directory rather than standing in for `$HOME`,
> still collapses everything flat, so the packaged unit's one knob becomes
> `Environment=AFKD_HOME=/var/lib/afkd` and the socket is `/var/lib/afkd/sock` at `0600`.
>
> **`$XDG_RUNTIME_DIR` is still rejected**, on the same three grounds the location paragraph
> above gives — uid-keyed versus directory-keyed `flock`, absent under `User=afkd`, and a
> fourth placement rule — none of which the split weakens. The third of those grounds cited
> "the standing rule is no XDG vocabulary"; that rule was **withdrawn**
> by ADR-0075, so read the rejection as resting on the first two, which are
> mechanical and unaffected.

> **Amended 2026-11-08 — `afkd top` reads no file of its own.** §5's client
> `top { endpoint; password }` block is gone. So is the client file that held it, `top.afk`
> under config language v2 ([ADR-0083](0083-config-language-v2.md)). With them go §6's
> stored password, §7's bullet that `afkd top` reads its client defaults from a file, and
> the open-questions row on storing the client password. The file carried things that need no
> file, and each now comes from elsewhere:
>
> - **Keys** are built in, each action on the key it had; `?` lists every key.
> - **Colours** follow the terminal `afkd top` runs in. A `COLORTERM` of `truecolor` or
>   `24bit` gets the 24-bit palette, any other terminal gets the 16 ANSI colours, and a
>   present, non-empty `NO_COLOR` gets none.
> - **The endpoint** has no default. With no target `afkd top` attaches to the local socket,
>   and only an `@host[:port]` target ([ADR-0079](0079-at-host-target-selector.md)) dials
>   TCP.
> - **The password** is asked for when the daemon wants one. `afkd top` and every one-shot
>   verb dial with none, answer a `challenge` (§6's dial-first exchange, unchanged) with a
>   prompt, and redial once. An `afkd.connect(endpoint, password=…)` in afk code dials
>   only with the password it writes, or with none when it writes none. It never prompts: a
>   challenge is the call's error, naming the endpoint.
>
> `top.afk` is no longer a name afkd knows: in a config root it is an ordinary file of
> package `main`. The host side is unchanged. The `daemon` block's `listen` and `password`
> (§5's `bind`, as v2 spells it) still opt into TCP and gate it. Nothing converts a leftover
> client file ([ADR-0069](0069-no-backward-compat-before-1.0.md)). The sections below stay
> as the record of what was decided then.

> **Amended 2026-12-03 — the client is the `afk` binary.** The client and every one-shot
> verb, script and plugin verb are the `afk` binary, so this record's `afkd top` is
> `afk top`. `afkd` is the daemon alone (`afkd [PATH]`, `--log-format`, `tool-proxy` and
> the `jail-*` helpers, and `--managed` until
> [ADR-0058](0058-headless-run-and-daemon-hardening.md)'s amendment of 2026-12-18); it
> refuses an afk word with the hint `afk <word>`, a refusal and not an alias
> ([ADR-0069](0069-no-backward-compat-before-1.0.md)).
> Releases ship both binaries and `afkd-<arch>-linux.tar.gz`; self-update,
> `cargo xtask install`, self-uninstall and the systemd unit handle the pair. The
> sections below stay as the record.


## Context

Today `afkd -i` runs the dashboard **in-process** with the supervisor: one process
holds both the `afkd-tui` front-end (on the main thread) and the supervisor (on a
background thread), wired together by two seams the front-end owns —
`Supervisor::with_reporter` (outbound observation) and `with_control` (inbound
commands). `run_mode(path, interactive)` routes `true` → `run_interactive`, `false`
→ `run_headless` ([ADR-0058](0058-headless-run-and-daemon-hardening.md) §1). The TUI
therefore only sees a daemon it *is*: you cannot watch a headless daemon, and you
cannot watch a daemon on another host at all.

The engine was built for exactly this split without knowing it. Both seams are
**OS-free and vendor-blind value surfaces**:

- **Outbound** — `crates/engine/src/report.rs` defines the `Reporter` **trait**:
  fire-and-forget `&self`/`-> ()` methods (`service_armed`, `service_paused`,
  `service_stopping`, `fire_started`, `step_entered`, `fire_ok`, `fire_failed`,
  `agent_finished`, `service_error`, `service_crashed`, `service_busy`,
  `quit_requested`) that name no TTY, no `std::process`, and no render vocabulary
  ([ADR-0024](0024-interactive-tui-dashboard.md)). The TUI already transcribes each
  call into a `ServiceEvent` on an mpsc channel via its `ChannelReporter`; the
  in-process dashboard is a deterministic fold over that event stream.
- **Inbound** — `crates/engine/src/control.rs` defines `enum ServiceControl`
  (`Start { name, recipe }`, `Stop(String)`, `Restart { name }`, `Fire { name }`,
  `Insert(Box<SupervisedService>)`) over `control_channel()`
  ([ADR-0026](0026-service-control-seam.md)). A plain enum naming a service by
  `String`; the supervisor owns the receiver and serializes dispatch.

The split is: put a **serializer** on each seam and a **socket** between the two
halves. The front-end becomes a network client of those two seams instead of an
in-process holder of them. Nothing in the engine core changes shape — the wire is a
new *backend* module that speaks the seams, exactly where `ChannelReporter`, the TUI,
and ADR-0059's `JsonSink` already live (outside `afkd-engine`, which stays
serializer-free).

Files this ADR designs against (for the implementation that follows):
`crates/engine/src/report.rs`, `crates/engine/src/control.rs`, `crates/cli/src/args.rs`
(the hand-rolled lexopt route classifier), `crates/config/src/model.rs` (top-level
settings), `crates/config/src/triggers.rs` + `crates/app` factories (the webhook
`listen` `host:port` precedent, default `127.0.0.1:8787`).

## Decision

### 1 — `afkd top` is a pure client; `afkd -i` is removed

`afkd top` **only attaches**. It never spawns, forks, or adopts a supervisor. If no
afkd daemon is running/reachable (local socket absent, TCP connection refused), it
**errors out** with a message pointing at how to start one (run a bare `afkd`, or the
systemd unit of [ADR-0058](0058-headless-run-and-daemon-hardening.md)) and exits
non-zero (exit 1, an operational failure in the [ADR-0003](0003-env-and-cli.md) table).

`afkd -i` / `--interactive` is a **hard removal**, not a deprecation shim. A bare
`afkd` is headless-only (the daemon); `afkd top` is the dashboard. Rationale: `-i` is
one season old ([ADR-0058](0058-headless-run-and-daemon-hardening.md)), the
daemon/client boundary is a clean conceptual break, and a shim (`-i` → spawn a daemon
then attach) would resurrect the in-process coupling this record exists to remove.
Blast radius the implementation must fix: the `Route::Run.interactive` field and
its parsing + tests in `args.rs`, the `run_mode`/`run_interactive` dispatch, help
text, and every `run -i` / `-i` cli/PTY harness driver.

**Amendment (2026-07-14) — the client has no drain verbs at all.** `afkd top`'s `q`
**detaches** the client; it never drains the daemon. The drain/force/abort affordances the
in-process dashboard carried are removed end to end ([ADR-0026](0026-service-control-seam.md)
amendment): there is no `AbortShutdown` command on the wire (it is struck from the inbound
`ServiceControl` list and the remotable operator subset above), no force-confirm modal, and
no abort. A draining daemon is forced only by a second OS signal, never by the client.

### 2 — The two seams are the wire boundary; the remotable control set is the operator subset

The socket serializes the two existing seams below (widened to a third — ADR-0027's
`LogSink` — by [ADR-0063](0063-log-lines-on-the-control-wire.md), which carries the
dashboard's log pane):

- **Event messages carry `Reporter` calls.** The socket server *is* a `Reporter`
  impl whose methods serialize a frame and write it to each attached client instead of
  pushing an in-process `ServiceEvent`. The protocol's event vocabulary is the
  `Reporter` method surface, **1:1** — not a new, TUI-shaped vocabulary. Any client
  (a third-party tool, a script) reconstructs the same deterministic fold the TUI
  runs today.
- **Command messages carry `ServiceControl`.** The socket server holds a control
  sender and injects each decoded command into the single control receiver the
  supervisor selects on.

The remotable command set is the **operator-intent** subset of `ServiceControl`:
`Start` (name only), `Stop`, `Restart`, `Fire` — the verbs a UI
issues (decision 3, remote = full control), plus one daemon-level verb, `reload`.
Deliberately **not** on the wire:
`Insert` and the `recipe` payload of `Start`. Those carry a
`Box<SupervisedService>` — an engine recipe built from the daemon's **own** loaded
config, a trait-object bag that is neither serializable nor meaningful cross-process,
and is minted by reload wiring ([ADR-0028](0028-cold-reload.md)), never by a UI. This
is a **protocol boundary, not a capability cut**: recipe-bearing reloads stay
daemon-internal (SIGHUP / interactive `Ctrl-R`), and a reload's *effects* reach
clients as ordinary outbound events (decision 8).

`reload` is the one wire command with **no `ServiceControl` backing**. It is not a
per-service control at all — the supervisor never reconciles config; the headless
main loop does — so it does not join the `ServiceControl` subset above. Instead it
asks the daemon to re-read **its own** config and reconcile, routing into the exact
config-reload path a SIGHUP already drives (its signal counterpart). It is
therefore **recipe-free** and carries **no config on the wire**: the client sends a
bare `{"type":"command","command":"reload"}`, and the daemon mints every recipe from
the config it re-reads itself — the same reason `Insert` / `Start { recipe }` stay
off-wire. Coalescing and keep-last-good semantics come for free from that shared
path, and the reconcile's add / start / drain-and-re-arm / remove transitions fan
out to attached clients as ordinary events (decision 8, an *outbound*-effects note
this *inbound* control message does not disturb).

### 3 — Wire protocol: versioned, newline-delimited JSON, client-agnostic

The protocol is a documented, client-agnostic contract — "what a client and daemon
agree to exchange," not "whatever the TUI happens to send."

- **Framing: JSONL** — one JSON object per line, UTF-8, `\n`-terminated. The same
  line-oriented shape ADR-0059's `JsonSink` already emits, so it is idiomatic here and
  trivially implementable in any language. A binary/length-prefixed framing was
  **rejected** as heavier for a client-agnostic wire with no matching precedent.
- **Serializer placement.** Serialization lives in a new **backend** protocol module
  (app layer), outside `afkd-engine`, so ADR-0059's "no serializer in the engine core"
  rule holds. That layer *may* use `serde_json` (it sits exactly where `ChannelReporter`,
  the TUI, and `JsonSink` already sit); serde is chosen over hand-rolled escaping
  because the wire is **bidirectional** and client-agnostic, where a real deserializer
  earns its keep (unlike the one-way `JsonSink`). Recorded as a deliberate tradeoff.
- **Handshake (versioned).** Client → `{ "afkd": "hello", "proto": <N> }`. Server →
  `{ "afkd": "welcome", "proto": <N>, "daemon": "<version>", "auth": "none" | "password" | "open" }`,
  or the auth challenge `{ "afkd": "challenge", "proto": <N> }` when the endpoint is
  password-gated and the `hello` carried none (see §6) — **implemented** as of the
  2026-07-20 amendment, where `"open"` also arrives (an unauthenticated TCP connection,
  the bind opted out; deliberately distinct from the UDS `"none"`). `proto` is a single
  integer protocol version. The skew rule below covers this family too: an unrecognised
  `afkd` tag decodes to a fieldless `Unknown` rather than faulting the read, so an older
  peer stops with a clear "unexpected handshake reply" instead of misreading a newer
  daemon's additive variant as a transport fault and retrying forever.
- **Message taxonomy.** Four `type`s: `event` (a `Reporter` call, e.g.
  `{ "type": "event", "event": "fire_ok", "service": "…", "elapsed_ms": … }`),
  `command` (a `ServiceControl` intent, e.g.
  `{ "type": "command", "command": "stop", "service": "…" }`), `log` (an ADR-0027
  `LogSink` line, added by [ADR-0063](0063-log-lines-on-the-control-wire.md)), and `meta`
  (handshake, auth, error, and the attach snapshot below). On attach the server **replays a seed
  snapshot** — the current service set and each service's state — so a late client
  renders a full dashboard immediately, mirroring how the in-process TUI seeds its
  model from config today. (Exact field spellings here are **illustrative**; the
  normative parts are the shape, the taxonomy, the handshake, and the skew rule.)
- **Version skew.** The handshake integer is authoritative. A client and daemon that
  disagree on the protocol version **refuse with a clear message** — no silent partial
  behaviour. Within a compatible version, growth is **additive**: unknown *fields* on a
  known message are ignored (forward-compatible), and an unknown *message type* is
  ignored by the receiver. This lets a newer daemon add event fields a change wants
  without breaking an older `top`, and vice-versa.

### 4 — Hosting endpoint: one listener in the daemon, fan-out to N clients

The listener lives **in the supervisor process** (the daemon), started by the run
wiring alongside the supervisor. It is gated on ADR-0059's `running` flag (interactive
**or** headless — not the hermetic `validate`/`doctor` build), exactly as
`webhook_bind` is, so `validate`/`doctor` never open a socket.

- **Always a local unix domain socket.** A running daemon **always** hosts a per-home
  UDS at `~/.afkd/afkd.sock` (amended 2026-08-05), alongside the ADR-0059 per-home
  file family (`lock`, `status.json`, `claims.json`). No config is needed for the
  local endpoint; `afkd top` with no args just attaches to it. The socket is created
  `0600` and removed on clean shutdown (a stale socket from a crash is unlinked and
  re-bound on next start, the same rebind discipline the run-lock uses).
- **TCP is opt-in.** A `host:port` TCP endpoint is bound **only** when a `bind` block
  is present in host afkd.conf (§5). Absent ⇒ UDS only.
- **Fan-out.** The single `Reporter` the supervisor drives becomes a **broadcasting**
  reporter: each call serializes once and is written to every attached client's socket,
  **best-effort per client** — a slow or dead client is dropped, never back-pressures
  the supervisor hot path (consistent with the fire-and-forget `Reporter` contract:
  methods must not block or fault).
- **Command multiplexing.** Every client's inbound commands funnel into the **one**
  control receiver the supervisor selects on. Each connection holds its own control
  sender; the supervisor already serializes control dispatch
  ([ADR-0026](0026-service-control-seam.md)), so N attached `top`s issuing
  `Stop`/`Fire` interleave safely with **no new concurrency primitive**.
- **Concurrent-client semantics.** All clients see the same event stream; any client's
  command affects the shared daemon; ordering among clients is the control channel's
  arrival order (last-writer-by-arrival). Multiple `afkd top` attached at once is a
  supported, first-class case.

### 5 — afkd.conf grammar: a host `bind` block and a client `top` block

Two new **top-level** settings blocks, modelled for *placement* on the existing
top-level `sparkline_style` / `runs_dir` directives (`crates/config/src/model.rs`
`Config`, stored as `Option<…Setting>` with source lines), and for *address grammar*
on the webhook trigger's opaque `host:port` `listen` (`triggers.rs`, adapter default
`127.0.0.1:8787` in the app factory).

**Host side — enable + secure TCP:**

```conf
bind {
  listen   "0.0.0.0:8787"          # presence-of-block-with-listen opts into TCP
  password @{env:AFKD_TOP_PASSWORD} # the host's expected secret (ADR-0056 ref allowed)
}
```

- Presence of `bind { … listen … }` is what **opts into TCP**; absent ⇒ UDS only, no
  password required.
- `listen` is an **opaque** `host:port` scalar, parsed exactly like the webhook
  `listen` — the config names no socket library; the wiring/adapter layer parses and
  binds it, and an unparseable address is a **fault stamped with `path:line`**, never
  a config-core concern.
- `password` is the host's expected secret: a scalar that may be an `@{env:…}`
  reference ([ADR-0056](0056-env-var-references-in-config-values.md)) so it need not
  sit in the file in plaintext. The **bare word** `password none` is not a secret but the
  §6 opt-out sentinel — the endpoint binds unauthenticated. Quotedness is load-bearing
  there, exactly as it is for [ADR-0066](0066-service-groups-and-tree-view.md)'s `group none`: a
  quoted `password "none"` is a literal six-letter password, and so is an `@`-reference
  that expands to `none`, because the sentinel is a **parse-time** decision made before
  substitution runs. The opt-out therefore cannot be produced by interpolation.
- Config shape: a `BindSetting` struct (`listen: String`, `password: Option<String>`,
  plus source lines), **opaque** like `RunsDirSetting` / the webhook `WebhookConfig`.
  Validation of the address and required-field shape lives in the wiring layer.

**Client side — default endpoint + optional stored password:**

```conf
top {
  endpoint "host:port"              # afkd top's default remote endpoint (TCP)
  password @{env:AFKD_TOP_PASSWORD} # optional stored secret (see §6, discouraged plaintext)
}
```

- Absent ⇒ `afkd top` attaches to the **local UDS** with no password.
- `endpoint` is a `host:port` (TCP); the UDS path (`~/.afkd/afkd.sock`) is an implicit
  default, not user-set.
- `password` supplies the secret non-interactively; plaintext is **discouraged** — the
  `@{env:…}` reference is the recommended form.

### 6 — Auth & security (explicit)

- **Mechanism = password.** TCP **requires** it **unless the bind explicitly opts out**
  with the bare-word `password none` (§5); UDS does **not** (local trust: the per-home dir
  + `0600` socket perms are the authority, the same trust boundary the per-home
  lock/status/claims already assume). The password gates TCP only. Fail-closed remains the
  default and the *only* other outcome: a missing, empty, or `@`-interpolated `password`
  still leaves the TCP endpoint **disabled**, so no typo or half-written edit can drop the
  gate — only the one deliberate spelling can.
- **Opting out (`password none`).** The opt-out is honest about what a shared secret on a
  plaintext transport was ever buying: on a trusted segment the real boundary is the
  network, and inventing a secret to retype at every attach adds ceremony without adding a
  boundary — and a weak one invites the belief that the endpoint is protected when it is
  not. It is **never silent**: a load-time `ConfigWarning` names it (rendered by
  `validate`), the daemon's startup line says the endpoint is open, and the welcome carries
  `auth: "open"` so a client can tell an unauthenticated TCP attach from the local UDS one.
  **Decision: a non-loopback `listen` warns harder, it does not refuse.** Refusing would
  re-introduce the very ceremony the opt-out removes for a VPN or LAN address, and afkd
  binds a `listen` as-is everywhere else. The loudness is split by layer: the static
  `validate` warning is **address-blind** (config-core parses no address, §5), while the
  daemon's startup line — which has the parsed address — is what names a non-loopback open
  endpoint specifically. None of this makes an open endpoint safe to expose beyond a
  trusted segment; the plaintext position below is unchanged by the opt-out.
- **Exchange (dial-first).** The client supplies the password in the handshake, but it
  **dials first** and prompts only if asked: it sends its stored `top { password }` (or its
  `@{env:…}`) if it has one and nothing otherwise, and the daemon answers `welcome` — or,
  for a password-less `hello` on a gated endpoint, `challenge`, on which the client prompts
  interactively (no echo) and redials once. So a stored password still means one dial and
  no prompt; an **open** endpoint and an unreachable one are never prompted for at all,
  where the superseded prompt-first flow extracted a secret before knowing whether anything
  wanted it. A `challenge` is sent **only** for a wholly absent password — a present but
  wrong one still gets the single generic `reject` below — so it is no missing-vs-wrong
  oracle for the secret: the client learns only what it already knew, that it sent nothing.
- **Check.** Compared server-side against `bind { password }` with a **constant-time**
  compare — the webhook secret's `ct_eq` is the in-repo precedent
  ([ADR-0055](0055-webhook-trigger.md) security section); reuse that discipline, never a
  short-circuiting `==`.
- **Plaintext exposure (stated plainly).** A v1 password over TCP is sent **in the
  clear** and is a **real exposure** on an untrusted network. Position: **TLS is out of
  scope for v1, deferred to a follow-up ADR.** TCP is opt-in, examples default the bind
  to loopback, and this ADR **recommends** fronting a TCP endpoint with an SSH tunnel or
  a TLS terminator (nginx/caddy — the same reverse-proxy posture ADR-0055 takes for the
  webhook), or restricting it to trusted networks, until the TLS ADR lands. The
  **default** path (UDS) never leaves the host and never crosses the wire in clear.

### 7 — CLI surface: `afkd top` (positional endpoint superseded by [ADR-0079](0079-at-host-target-selector.md))

- A new `top` command word in `crates/cli/src/args.rs`'s hand-rolled classifier: a
  `Route::Top` and `Command::Top`. `afkd top` ⇒ local UDS (or the client `top { endpoint }`
  default). `top` takes no `-i` / `--log-format` (those are run-only) and refuses a surplus
  flag exactly as `validate` / `doctor` do.
- **Superseded in part by [ADR-0079](0079-at-host-target-selector.md):** the TCP endpoint
  was **one optional positional** here (`Route::Top { endpoint: Option<String> }`,
  `afkd top <ip:port>`). Naming a daemon turned out to be a property of the *invocation*,
  not of `top` — no other daemon-facing verb could reach that slot — so the address moved to
  the position-free `@host[:port]` target (`afkd @<ip:port> top`) and `top`'s positional was
  retired. Everything downstream of the parser is unchanged: the same `Option<String>`
  reaches `run_top`.
- **Remove `-i` / `--interactive`** entirely (decision 1): drop the `interactive` field
  from `Route::Run` and its parsing.
- **No-daemon-reachable path.** Attaching to a missing UDS / a refused TCP connection
  prints a clear error pointing at how to start afkd and exits **1**.
- `afkd top` **reads afkd.conf** for its client defaults (the `top { }` block) — the
  default endpoint and the optional stored password.
- The `reload` wire command (decision 2) is what lets `afkd top` bind `Ctrl-R` to a
  **cold reload**, the client counterpart of the in-process dashboard's `Ctrl-R`: the
  keystroke sends a bare `reload` command and the daemon re-reads its own config. The
  wire verb and the daemon-side host routing land with the socket host; the `Ctrl-R`
  keybinding that sends it lands with the `afkd top` client.

### 8 — Migration / compatibility

- **`-i` removal is hard** (justified in decision 1); the follow-up change owns the blast
  radius listed there.
- **Existing tiers are untouched and file-based.** Headless mode
  ([ADR-0058](0058-headless-run-and-daemon-hardening.md)) and `afkd status`
  ([ADR-0059](0059-headless-observability-and-claim-reaper.md)) stay **file-based and
  unchanged** — `status.json` / `lock` / `claims.json` are not touched.
  The socket is **additive live plumbing**: `afkd top` is a live attach, `afkd status` a
  one-shot snapshot read, and they coexist (a `top` and a `status` can observe the same
  daemon at once).
- **SIGHUP reload with clients attached** (open question). A reload reconciles services
  ([ADR-0058](0058-headless-run-and-daemon-hardening.md) §3 /
  [ADR-0028](0028-cold-reload.md)); the resulting add / removed / changed transitions flow
  out as **ordinary events** on the broadcasting reporter, and attached clients re-render
  from that stream. No client disconnects on reload, and no reload-specific protocol
  message is needed beyond the event channel.

## Consequences

`afkd top` observes and controls a daemon it is no longer part of — a headless
systemd-managed daemon can finally be watched live, and `afkd @<ip:port> top` reaches a
daemon on another host. The wire is the two seams the engine already exposed, so the
engine core stays serializer-free and TTY-free; the new surface is one backend protocol
module plus a socket listener in the run wiring, plus the `bind`/`top` config blocks and
the `top` CLI route. A third party can write another client against the documented JSONL
protocol — `top` is one client, not the protocol. The default local case (UDS, no
password) is zero-config and never crosses the wire in clear.

## Open questions — resolved

| Open question | Position taken |
|---|---|
| TLS in-scope or follow-up? | **Follow-up ADR.** v1 is plaintext; TCP is opt-in with a loud caveat, a loopback-by-default example, and a tunnel/TLS-terminator recommendation. |
| Does the local UDS need the password? | **No.** Local trust (per-home dir + `0600` socket perms) is sufficient; the password gates **TCP only**. |
| Socket filename/location | **`~/.afkd/afkd.sock`** (amended 2026-08-05; was `~/.afkd/sock`), home-anchored beside the ADR-0059 per-home file family. |
| Client password storage format | Interactive prompt is the default; a stored `top { password }` is supported but **plaintext is discouraged** — the `@{env:…}` reference ([ADR-0056](0056-env-var-references-in-config-values.md)) is recommended. |
| Reload while clients attached | Reconcile transitions push out as ordinary events; clients re-render; **no disconnect**. |

## Non-goals / deferred

Bounded so the implementation can be carved cleanly:

- **The implementation itself** — this record is ADR-only; no source changes land here.
- **TLS / transport encryption** — a named follow-up ADR (see §6).
- **Auth hardening beyond a single shared password** — no per-user accounts, no
  rotation.
- **Daemon discovery** — no mDNS/registry; you name the endpoint (or attach to the local
  UDS).
- **Multi-daemon aggregation** — one `top` = one daemon.
- **Recipe-bearing remote reload** — `Insert` and `Start { recipe }` stay host-internal
  (§2); a remote client cannot inject a service recipe.
