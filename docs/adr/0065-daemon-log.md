# ADR-0065 — A real daemon log at `~/.afkd/daemon.log`, rotated on each start

Status: accepted, 2026-07-13; amended 2026-07-14 (records are also teed to stdout so they
reach the journal — see the "Also to the journal" decision below). A durable, always-on
transcript of the **daemon's own** life — start, exit, signals, config reloads, daemon-
level service lifecycle, and control-socket client activity — written to
`~/.afkd/daemon.log` **and** stdout, and rotated to `daemon.log.old` on each start.

Scope: one new per-home file in ADR-0059's family, the events routed onto it, the rule
that afkd's own records honor `--log-format` while child output is passed through as-is,
and the CLI/doc text that follows. No new logging framework, no new JSON schema, no log
levels.

## Context

afkd had **no** daemon log. The only persisted transcript was per-run (`run.log`,
ADR-0050), so anything that happened *outside* a run left no trace at all — including the
daemon's own death. A daemon that exited overnight was indistinguishable from one that was
never started. Most of what one would want to see was already *emitted* — as bare
`eprintln!("afkd: …")` from `crates/app/src/headless.rs` (start banner, reload narration,
signal-handler-install failure, control-socket unavailable) — but those bypass the
ADR-0027 `LogSink` seam entirely: unstamped, and invisible to `--log-format=json`.

The per-home file family already exists — `lock`, `status.json`, `claims.json`
(ADR-0059 §3), and `sock` (ADR-0060 §4). A daemon log is the missing sibling.

> **Amended 2026-08-05:** the control socket's leaf is now `afkd.sock`
> ([ADR-0060](0060-client-server-split-and-afkd-top.md) §4 amendment) — a name read outside
> `.afkd/` keeps the `afkd.` stem. `daemon.log`/`daemon.log.old` are pure state files and
> keep their de-stuttered names.

## Decision

**A per-home `~/.afkd/daemon.log`, rotated on start.** Each daemon start moves an existing
`daemon.log` to `daemon.log.old` and opens a fresh one, so the current life and the one
before it are always on disk and the file cannot grow without bound. A new file, de-
stuttered like the rest of the family (no legacy `afkd.*` alias to migrate).

**It rides the existing `LogSink` seam** rather than a new framework: each event is one
line through a `FileSink` (the open file behind a mutex, flushed per line) wrapped by the
format `--log-format` chose — `StampingSink` (`console`, the `yymmdd hh:mm:ss.sss` stamp,
the default) or `JsonSink` (`json`, one `{"ts","service":"afkd","stream","message"}`
object per line). The only structural change is giving `JsonSink` a pluggable byte
destination (`with_sink`) so it can target a file instead of stdout — the one
unavoidable adaptation in reusing `JsonSink::new("afkd", clock)` rather than building new
machinery.

**The capture set.** Start (version, pid, config path; then which services armed and which
stayed parked). **The exit, always and above all** — every exit route writes a final line
with a **reason and an exit code**: a clean drain / `afkd_quit` (graceful, 0), a forced
second interrupt (forced, 130), a signal-install refusal or an unhonorable-sandbox refusal
(1), and a **panic** via a chained process hook (the previous hook still prints the stderr
backtrace, then the daemon-log line lands — a panicking daemon must not die silently).
Signals received, named (`SIGINT`/`SIGTERM`/`SIGHUP`, distinguished by a tiny observer hook
on the signal forwarder — the `SignalSource` seam still collapses the two shutdown
signals). Config reloads (SIGHUP or the wire `reload`): every outcome — added / stale /
orphaned / dropped, keep-last-good, no-op. Daemon-level service lifecycle
(armed/stopped/crashed/error, from the reporter the run already drives). Control-socket
client attach/detach, handshake **refusals**, and each control command acted on, **named
with the sending client's id**. Control-plane **accept-loop health**, named by endpoint
(`uds`/`tcp`): a run of transient accept errors (edge-triggered — one line when the run
starts, one naming the count when the pressure lets go, so an fd storm cannot flood the
transcript: a loop pinned at the fd ceiling flaps rather than failing steadily, so a run
ends on a quiet stretch, not on the next single success), a handler thread that could not
be spawned, and the loop's own exit with the error that ended it — an accept loop that dies
must never do it silently.

**The JSON field set is unchanged** — the same four fields (`ts`, `service`, `stream`,
`message`). No per-event columns (`exit_code`, `signal`, `client_id`, …): that is the "new
machinery" this design avoids, and a second record type. Structured detail lives inside
`message` in stable `key=value` tokens (`exited: reason=graceful code=0`), so one record
shape is shared with service output and stays greppable / Loki-queryable. No levels — each
line is a self-describing event, matching the flat existing sinks.

**`--log-format` applies to this file** (ADR-0059 shaped only the *service* stdout stream).
This settles the rule, written down here: **afkd's own records honor `--log-format`; child
output is passed through as-is.** That is why `run.log` keeps ignoring the flag — it is
verbatim agent/command stdout, not a record stream — and it is *not* an inconsistency.
([ADR-0059](0059-headless-observability-and-claim-reaper.md)'s 2026-07-14 amendment pushes
the same line one step further: under a daemon that verbatim child output no longer rides
the journal at all — it lands in `run.log` only, while afkd's records keep teeing to
stdout.) The
flag's help text stops being "Headless log stream" and becomes a record format for afkd's
own logs (daemon.log + stdout).

**Also to the journal (amended 2026-07-14).** The record path fans below the formatter: a
`DaemonTee` sink takes the already-framed line and writes it to real **stdout** *and*, when
open, `daemon.log` — byte-identical after `--log-format`. This exists because `daemon.log`
keeps only two lives (the current one and one `.old`, discarded on the next start), so the
single most valuable line afkd emits — *why the daemon exited* — self-destructs two starts
later and, being file-only, was **never** visible to `journalctl`. Teeing to stdout hands
the transcript to systemd, whose retention, rotation, and disk caps `daemon.log` lacks;
the file remains for the no-systemd case. The tee sits below the formatter (not above) so
the framing is applied once and the two branches cannot drift; it is a trivial two-branch
sink rather than a reuse of engine's `RunFileTee` (which tees *different* framing and re-
points its file per run — neither fits here).

**Best-effort, never run state.** A home/file fault degrades to a no-op log, never faulting
the run — the same observability posture as the status file and control socket. The tee
*improves* this: an unwritable `~/.afkd` now degrades only the **file** branch to absent,
and the record still reaches stdout (the journal) rather than being lost — the daemon's
story survives even when its home is unwritable. Only a wholly unresolvable home (no
`$AFKD_HOME`/`$HOME`) leaves a full no-op log. The run holds the per-home lock (ADR-0058),
so the daemon is the single writer; SIGKILL stays uncatchable and unlogged, backstopped by
the status-file/lock cross-check exactly as before.

## Alternatives rejected

- **Per-event JSON columns** (a Loki user querying `exit_code` as a field). Rejected per
  the "no new machinery" constraint: it forks the one record shape service output shares.
  The stable `key=value` `message` keeps it machine-parseable without a second schema.
- **A generic "shutdown signal received" line** without SIGINT/SIGTERM identity. Rejected:
  the three signals are a first-class capture item; the observer hook is a
  tiny additive change that does not touch the `SignalSource` contract.
- **Hand-rolling JSON app-side** to avoid touching `JsonSink`. Rejected: it would duplicate
  the private escaper; `with_sink` is the minimal, additive honoring of "reuse `JsonSink`".

## Consequences

- One more per-home file, extending ADR-0059's family; documented under `~/.afkd`.
- `JsonSink` gains a byte destination (`with_sink`); `new` is unchanged (defaults to
  stdout, byte-identical).
- `SignalListener` gains `install_with_observer`; `install` delegates with a no-op, so
  every existing caller and the TUI are unchanged.
- The `eprintln!` operator diagnostics stay on stderr (the live console) **and** now also
  reach the log — the stderr line is not removed. They are *not* doubled onto the journal:
  the record tee only carries daemon *records* to stdout and never touches stderr, so a
  diagnostic and its (differently-registered) record ride disjoint streams.
- Daemon records now tee to stdout (a `DaemonTee` below the formatter), so `journalctl -u
  afkd` shows the daemon's own start/exit/reload records — previously zero, file-only.
- `--log-format` help/doc text updated; `run.log`'s flag-blindness is now a *documented
  rule*, not an oversight.
